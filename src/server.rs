//! Tiny token-gated HTTP server: mobile page with today's suggestions, provider cards,
//! sign-up links and a form that pastes an API key into `~/.hermes/.env`.

use crate::catalog::{self, Provider};
use crate::date;
use crate::envfile;
use crate::state::{self, State};
use std::collections::hash_map::DefaultHasher;
#[cfg(unix)]
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Read;
use tiny_http::{Header, Request, Response};

/// Security headers sent on every response, including 404s.
pub const SECURITY_HEADERS: &[(&str, &str)] = &[
    ("Cache-Control", "no-store"),
    ("Referrer-Policy", "no-referrer"),
    ("Content-Security-Policy", "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'"),
    ("X-Frame-Options", "DENY"),
    ("X-Content-Type-Options", "nosniff"),
];

const MAX_BODY: usize = 16 * 1024;

/// HTML-escape dynamic text.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decode an `application/x-www-form-urlencoded` component (`+` is space, `%XX` is a byte).
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => match (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                (Some(hi), Some(lo)) => {
                    out.push((hi << 4) | lo);
                    i += 3;
                }
                _ => {
                    out.push(b'%');
                    i += 1;
                }
            },
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse a urlencoded form body into key/value pairs (order preserved).
pub fn parse_form(body: &str) -> Vec<(String, String)> {
    body.split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

/// Constant-time token comparison.
pub fn token_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn matches_token_path(path: &str, token: &str, suffix: &str) -> bool {
    path.strip_prefix("/t/")
        .and_then(|rest| rest.strip_suffix(suffix))
        .map(|candidate| token_eq(candidate, token))
        .unwrap_or(false)
}

fn valid_token(t: &str) -> bool {
    (8..=128).contains(&t.len()) && t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn random_token() -> String {
    let mut bytes = [0u8; 16];
    #[cfg(unix)]
    {
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            if f.read_exact(&mut bytes).is_ok() {
                return bytes.iter().map(|b| format!("{b:02x}")).collect();
            }
        }
    }
    #[cfg(not(unix))]
    {
        if getrandom::getrandom(&mut bytes).is_ok() {
            return bytes.iter().map(|b| format!("{b:02x}")).collect();
        }
    }
    // Fallback only if the OS random source is unavailable.
    let mut out = String::new();
    for round in 0u64..2 {
        let mut h = DefaultHasher::new();
        date::now_unix().hash(&mut h);
        std::process::id().hash(&mut h);
        round.hash(&mut h);
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

fn redact_path(path: &str, token: &str) -> String {
    if token.is_empty() {
        return path.to_string();
    }
    path.replace(token, "***")
}

fn respond(request: Request, status: u16, content_type: &str, body: String) -> u16 {
    let header = Header::from_bytes(&b"Content-Type"[..], content_type.as_bytes()).expect("static header");
    let mut response = Response::from_data(body.into_bytes()).with_status_code(status).with_header(header);
    for (name, value) in SECURITY_HEADERS {
        response.add_header(Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("static header"));
    }
    let _ = request.respond(response);
    status
}

const CSS: &str = r#"
:root{--bg:#f2f5f8;--card:#ffffff;--text:#13202d;--muted:#56697b;--line:#d9e1ea;--accent:#0b5fd0;--code:#eef2f6;--new:#0a7d3b;--new-bg:#d9f5e3;--pill:#e8eef5;--ok:#0a7d3b;--err:#a11b1b;--flash:#d9f5e3}
@media (prefers-color-scheme:dark){:root{--bg:#0e141a;--card:#172029;--text:#e8eff6;--muted:#9fb0c0;--line:#2a3846;--accent:#62acff;--code:#0f1922;--new:#7ee2a8;--new-bg:#123a25;--pill:#22303e;--ok:#7ee2a8;--err:#ff9a9a;--flash:#123a25}}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--text);font:16px/1.55 system-ui,-apple-system,"Segoe UI",Roboto,Helvetica,Arial,sans-serif}
main{max-width:700px;margin:0 auto;padding:18px 14px 56px}
.kicker{margin:0;font-size:12px;letter-spacing:.14em;font-weight:700;color:var(--accent)}
h1{margin:2px 0 4px;font-size:28px;line-height:1.2}
h2{margin:26px 0 10px;font-size:19px}
h3{margin:0;font-size:17px}
.sub{margin:0;color:var(--muted);font-size:14px}
a{color:var(--accent)}
.flash{background:var(--flash);border:1px solid var(--line);border-radius:10px;padding:10px 12px;margin:14px 0;font-weight:600}
.warn{background:#fff1d6;color:#6b3d00;border:1px solid #f0d49a;border-radius:10px;padding:10px 12px;margin:14px 0}
@media (prefers-color-scheme:dark){.warn{background:#3a2a12;color:#ffd08a;border-color:#6b4a1c}}
.card{background:var(--card);border:1px solid var(--line);border-radius:14px;padding:14px;margin:12px 0}
.card-head{display:flex;flex-wrap:wrap;align-items:center;gap:8px}
.badge{display:inline-block;font-size:11px;font-weight:700;letter-spacing:.06em;padding:1px 7px;border-radius:999px;background:var(--new-bg);color:var(--new)}
.pill{display:inline-block;font-size:12px;padding:1px 8px;border-radius:999px;background:var(--pill);color:var(--muted)}
.pill.have{color:var(--ok);font-weight:600}
.notes{margin:8px 0;font-size:15px}
.links{display:flex;flex-wrap:wrap;gap:8px;margin:10px 0}
.links a{display:inline-block;padding:9px 12px;border-radius:10px;border:1px solid var(--accent);text-decoration:none;font-weight:600;font-size:14px}
.links a.primary{background:var(--accent);color:#fff}
.meta{margin:6px 0;color:var(--muted);font-size:12px;word-break:break-all}
code{background:var(--code);padding:1px 5px;border-radius:5px;font-size:12.5px}
details{margin:8px 0}
summary{cursor:pointer;font-weight:600;font-size:14px}
ul.models{list-style:none;padding:0;margin:8px 0 0;display:flex;flex-wrap:wrap;gap:6px}
ul.models li{background:var(--code);border-radius:8px;padding:4px 8px;font-size:12.5px;display:flex;align-items:center;gap:6px}
ol.steps{margin:8px 0;padding-left:22px;font-size:14px}
form{margin-top:12px;padding-top:10px;border-top:1px dashed var(--line);display:flex;flex-direction:column;gap:8px}
label{font-size:13px;font-weight:600}
input[type=password]{width:100%;padding:11px 12px;border:1px solid var(--line);border-radius:10px;background:var(--bg);color:var(--text);font-size:16px}
button{padding:11px 14px;border:0;border-radius:10px;background:var(--accent);color:#fff;font-size:15px;font-weight:700}
.hint{margin:8px 0 0;color:var(--muted);font-size:12px}
.ok{color:var(--ok);font-weight:600;font-size:14px;margin:8px 0 0}
.suggest{margin:0;padding-left:20px}
.suggest li{margin:8px 0}
footer{margin-top:30px;color:var(--muted);font-size:12px;border-top:1px solid var(--line);padding-top:12px}
"#;

fn new_badge() -> &'static str {
    r#"<span class="badge">NEW</span>"#
}

fn key_pill(p: &Provider) -> String {
    if !p.needs_key {
        return r#"<span class="pill have">no key needed</span>"#.to_string();
    }
    match envfile::lookup_any(&p.env_var, &p.alt_envs) {
        Some(hit) => format!(r#"<span class="pill have">key on file · {}</span>"#, esc(&hit.env_var)),
        None => r#"<span class="pill">no key yet</span>"#.to_string(),
    }
}

fn provider_card(p: &Provider, token: &str, state: &State) -> String {
    let is_new_provider = state.new_providers.iter().any(|id| id == &p.id);
    let mut h = String::new();
    h.push_str(&format!(r#"<article class="card" id="p-{}">"#, esc(&p.id)));
    h.push_str(r#"<div class="card-head">"#);
    h.push_str(&format!("<h3>{}</h3>", esc(&p.name)));
    if is_new_provider {
        h.push_str(new_badge());
    }
    h.push_str(&key_pill(p));
    h.push_str("</div>");
    h.push_str(&format!(r#"<p class="notes">{}</p>"#, esc(&p.free_notes)));

    h.push_str(r#"<div class="links">"#);
    h.push_str(&format!(
        r#"<a class="primary" href="{}" target="_blank" rel="noopener noreferrer">Sign up</a>"#,
        esc(&p.signup_url)
    ));
    h.push_str(&format!(
        r#"<a href="{}" target="_blank" rel="noopener noreferrer">API key page</a>"#,
        esc(&p.keys_url)
    ));
    h.push_str("</div>");

    let mut envs = vec![p.env_var.clone()];
    envs.extend(p.alt_envs.iter().cloned());
    let env_label = envs.iter().map(|e| format!("<code>{}</code>", esc(e))).collect::<Vec<_>>().join(" / ");
    h.push_str(&format!(
        r#"<p class="meta">Env {} · Base <code>{}</code></p>"#,
        env_label,
        esc(&catalog::base_url_for(p))
    ));

    if !p.models.is_empty() {
        let items: Vec<String> = p
            .models
            .iter()
            .map(|m| {
                let badge = if state.new_models.iter().any(|n| n == m) { new_badge() } else { "" };
                format!("<li><code>{}</code>{}</li>", esc(m), badge)
            })
            .collect();
        h.push_str(&format!(
            r#"<details open><summary>Free model ids ({})</summary><ul class="models">{}</ul></details>"#,
            p.models.len(),
            items.join("")
        ));
    } else {
        h.push_str(r#"<p class="hint">No free model ids listed yet — open the API key page or provider dashboard for the current list.</p>"#);
    }

    let steps: Vec<String> = p.signup_steps.iter().map(|s| format!("<li>{}</li>", esc(s))).collect();
    h.push_str(&format!(
        r#"<details><summary>Sign-up steps</summary><ol class="steps">{}</ol></details>"#,
        steps.join("")
    ));

    if p.needs_key {
        if let Some(hit) = envfile::lookup_any(&p.env_var, &p.alt_envs) {
            h.push_str(&format!(
                r#"<p class="ok">Key present in <code>{}</code> ({}) — paste a new value to replace it.</p>"#,
                esc(&hit.source),
                esc(&hit.env_var)
            ));
        }
        h.push_str(&format!(
            r#"<form method="post" action="/t/{}/key" autocomplete="off"><input type="hidden" name="provider" value="{}"><label for="key-{}">Paste {} API key</label><input id="key-{}" type="password" name="api_key" placeholder="{}" required autocomplete="off" autocapitalize="off" spellcheck="false"><button type="submit">Save key</button></form>"#,
            esc(token),
            esc(&p.id),
            esc(&p.id),
            esc(&p.name),
            esc(&p.id),
            esc(&p.env_var)
        ));
        h.push_str(r#"<p class="hint">Saved to ~/.hermes/.env with mode 0600. The value is never shown again — only its last 4 characters.</p>"#);
    } else {
        h.push_str(r#"<p class="ok">No key needed — this endpoint is public.</p>"#);
    }
    h.push_str("</article>");
    h
}

/// Render the mobile page. Inline CSS only; no scripts, no external assets.
pub fn render_page(token: &str, state: &State, providers: &[Provider], flash: Option<&str>) -> String {
    let today =
        if state.last_refresh.is_empty() { date::utc_date(date::now_unix()) } else { state.last_refresh.clone() };
    let keyed =
        providers.iter().filter(|p| !p.needs_key || envfile::lookup_any(&p.env_var, &p.alt_envs).is_some()).count();

    let mut h = String::new();
    h.push_str("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">");
    h.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">");
    h.push_str("<meta name=\"referrer\" content=\"no-referrer\">");
    h.push_str(&format!("<title>Free Council — {}</title><style>{CSS}</style></head><body><main>", esc(&today)));

    h.push_str(r#"<header><p class="kicker">FREE COUNCIL</p><h1>Today's free LLMs</h1>"#);
    h.push_str(&format!(
        r#"<p class="sub">{} (UTC) · {} free OpenRouter models · {} new · {} providers tracked · {} with a key or keyless</p></header>"#,
        esc(&today),
        state.openrouter_models.len(),
        state.new_models.len(),
        providers.len(),
        keyed
    ));

    if let Some(msg) = flash {
        h.push_str(&format!(r#"<p class="flash">{}</p>"#, esc(msg)));
    }
    if state.last_refresh.is_empty() {
        h.push_str(r#"<p class="warn">No refresh has run yet on this machine. Run <code>free-council refresh</code> (or <code>free-council daily</code>) and reload this page.</p>"#);
    }

    h.push_str(r#"<section><h2>Today's suggestions</h2>"#);
    let new_providers: Vec<&Provider> =
        providers.iter().filter(|p| state.new_providers.iter().any(|id| id == &p.id)).collect();
    if state.last_refresh.is_empty() {
        h.push_str("<p>Run a refresh to see today's new free models and providers.</p>");
    } else if new_providers.is_empty() && state.new_models.is_empty() {
        h.push_str("<p>No new free providers or models today. The free seats below are still open — paste a key for any provider you have not set up yet.</p>");
    } else {
        if !new_providers.is_empty() {
            h.push_str("<p><strong>Sign up for these today:</strong></p><ul class=\"suggest\">");
            for p in &new_providers {
                h.push_str(&format!(
                    r##"<li><a href="{}" target="_blank" rel="noopener noreferrer"><strong>{}</strong></a> — {} · <a href="#p-{}">card</a></li>"##,
                    esc(&p.signup_url),
                    esc(&p.name),
                    esc(&p.free_notes),
                    esc(&p.id)
                ));
            }
            h.push_str("</ul>");
        }
        if !state.new_models.is_empty() {
            let chips: Vec<String> =
                state.new_models.iter().map(|id| format!("<li><code>{}</code></li>", esc(id))).collect();
            h.push_str(&format!(
                r#"<p><strong>New free models today:</strong></p><ul class="models">{}</ul>"#,
                chips.join("")
            ));
        }
    }
    h.push_str("</section>");

    h.push_str(&format!(r#"<section><h2>Providers ({})</h2>"#, providers.len()));
    for p in providers {
        h.push_str(&provider_card(p, token, state));
    }
    h.push_str("</section>");

    if !state.openrouter_models.is_empty() {
        h.push_str(&format!(
            r#"<section><h2>All free OpenRouter models ({})</h2><div class="card"><ul class="models">"#,
            state.openrouter_models.len()
        ));
        for m in &state.openrouter_models {
            let badge = if state.new_models.iter().any(|n| n == &m.id) { new_badge() } else { "" };
            h.push_str(&format!(
                r#"<li><code>{}</code>{} <span class="pill">{}</span></li>"#,
                esc(&m.id),
                badge,
                esc(&crate::model::fmt_context(m.context_length))
            ));
        }
        h.push_str("</ul></div></section>");
    }

    h.push_str(&format!(
        r#"<footer>free-council {} · token-protected page, 404 without the token · keys live in ~/.hermes/.env (mode 0600) · this page loads no external scripts, styles or fonts</footer>"#,
        env!("CARGO_PKG_VERSION")
    ));
    h.push_str("</main></body></html>");
    h
}

fn handle_page(token: &str, flash: Option<&str>) -> (u16, &'static str, String) {
    let st = state::load_state();
    let providers = catalog::providers(&st.openrouter_models);
    (200, "text/html; charset=utf-8", render_page(token, &st, &providers, flash))
}

fn handle_post(mut request: Request, token: &str) -> u16 {
    let mut body = Vec::new();
    let read = request.as_reader().take((MAX_BODY + 1) as u64).read_to_end(&mut body);
    if read.is_err() {
        return respond(request, 400, "text/plain; charset=utf-8", "could not read body\n".into());
    }
    if body.len() > MAX_BODY {
        return respond(request, 413, "text/plain; charset=utf-8", "form body too large\n".into());
    }
    let Ok(text) = String::from_utf8(body) else {
        return respond(request, 400, "text/plain; charset=utf-8", "body is not UTF-8\n".into());
    };
    let fields = parse_form(&text);
    let get = |name: &str| fields.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let provider_id = get("provider").unwrap_or_default();
    let api_key = get("api_key").unwrap_or_default().trim().to_string();

    let st = state::load_state();
    let providers = catalog::providers(&st.openrouter_models);
    let Some(provider) = providers.iter().find(|p| p.id == provider_id) else {
        return respond(request, 400, "text/plain; charset=utf-8", "unknown provider id\n".into());
    };
    if !provider.needs_key {
        return respond(
            request,
            400,
            "text/plain; charset=utf-8",
            format!("{} needs no key; nothing to save\n", provider.name),
        );
    }
    if let Err(msg) = envfile::validate_key_value(&api_key) {
        return respond(request, 400, "text/plain; charset=utf-8", format!("invalid api_key: {msg}\n"));
    }
    let env_path = state::env_path();
    match envfile::upsert_var(&env_path, &provider.env_var, &api_key) {
        Ok(replaced) => {
            let action = if replaced { "updated" } else { "saved" };
            // Only the env var name and the masked last four characters are ever echoed.
            let flash = format!("{action} {} ending {}", provider.env_var, envfile::mask_suffix(&api_key));
            let (code, ct, html) = handle_page(token, Some(&flash));
            respond(request, code, ct, html)
        }
        Err(e) => {
            eprintln!("warning: could not update {}: {}", env_path.display(), e.kind());
            respond(request, 500, "text/plain; charset=utf-8", "could not write ~/.hermes/.env\n".into())
        }
    }
}

/// Serve the page until interrupted. Returns the process exit code.
pub fn run(port: u16, bind: &str, token: Option<String>) -> i32 {
    let token = match token {
        Some(t) => {
            if !valid_token(&t) {
                eprintln!("error: --token must be 8-128 characters of ASCII letters, digits, '-', '_' or '.'");
                return 2;
            }
            t
        }
        None => random_token(),
    };
    let server = match tiny_http::Server::http((bind, port)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: cannot bind {bind}:{port}: {e}");
            return 1;
        }
    };
    let actual_port = server.server_addr().to_ip().map(|a| a.port()).unwrap_or(port);
    println!("free-council page: http://{bind}:{actual_port}/t/{token}");
    if bind == "0.0.0.0" || bind == "::" {
        println!("bound on all interfaces: use your machine's LAN address and keep the token private");
    }
    println!("every route needs the token; anything else is 404. Ctrl-C to stop.");

    for request in server.incoming_requests() {
        let method = request.method().as_str().to_string();
        let url = request.url().to_string();
        let path = url.split('?').next().unwrap_or("").to_string();
        let is_page = matches_token_path(&path, &token, "") || matches_token_path(&path, &token, "/");
        let is_post = matches_token_path(&path, &token, "/key");
        let status = if method == "POST" && is_post {
            handle_post(request, &token)
        } else if method == "GET" && is_page {
            let (code, ct, html) = handle_page(&token, None);
            respond(request, code, ct, html)
        } else if is_page || is_post {
            respond(request, 405, "text/plain; charset=utf-8", "method not allowed\n".into())
        } else {
            respond(request, 404, "text/plain; charset=utf-8", "Not found\n".into())
        };
        println!("{method} {} -> {status}", redact_path(&path, &token));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_html() {
        assert_eq!(esc(r#"<a href="x">&'</a>"#), "&lt;a href=&quot;x&quot;&gt;&amp;&#39;&lt;/a&gt;");
    }

    #[test]
    fn decodes_forms() {
        let pairs = parse_form("provider=google-ai-studio&api_key=AIza%2Dtest%2Bkey&empty=");
        assert_eq!(pairs[0], ("provider".into(), "google-ai-studio".into()));
        assert_eq!(pairs[1], ("api_key".into(), "AIza-test+key".into()));
        assert_eq!(pairs[2], ("empty".into(), String::new()));
        assert_eq!(percent_decode("a+b%20c%zz%2"), "a b c%zz%2");
    }

    #[test]
    fn token_comparison_and_paths() {
        assert!(token_eq("abc", "abc"));
        assert!(!token_eq("abc", "abd"));
        assert!(!token_eq("abc", "abcd"));
        assert!(matches_token_path("/t/secret123", "secret123", ""));
        assert!(matches_token_path("/t/secret123/", "secret123", "/"));
        assert!(matches_token_path("/t/secret123/key", "secret123", "/key"));
        assert!(!matches_token_path("/t/secret124/key", "secret123", "/key"));
        assert!(!matches_token_path("/t/secret123/key/extra", "secret123", "/key"));
        assert!(!matches_token_path("/", "secret123", ""));
    }

    #[test]
    fn token_charset_is_strict() {
        assert!(valid_token("abcdefgh"));
        assert!(valid_token("A1-b_2.c"));
        assert!(!valid_token("short"));
        assert!(!valid_token("has space here"));
        assert!(!valid_token("bad/slash/123"));
    }

    #[test]
    fn generated_token_is_long_hex() {
        let t = random_token();
        assert!(valid_token(&t));
        assert_eq!(t.len(), 32);
        assert_ne!(t, random_token());
    }
}
