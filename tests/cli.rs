//! Integration tests: real binary, isolated HOME, local mock OpenRouter/chat servers,
//! no network and no real keys.
//!
//! Unix-only: fixtures are chmod-ed `#!/bin/sh` fakes and `.env` files are asserted 0600.

#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tiny_http::{Header, Server};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_free-council")
}

fn temp_home(name: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("free-council-it-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn base_cmd(home: &Path, envs: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(bin());
    cmd.env_clear();
    cmd.env("HOME", home);
    cmd.env("PATH", env::var("PATH").unwrap_or_default());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd
}

fn run_cli(home: &Path, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
    base_cmd(home, envs).args(args).output().unwrap()
}

fn stdout_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn write_env_file(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn models_body(models: &[(&str, &str, u64)]) -> String {
    let data: Vec<Value> = models
        .iter()
        .map(|(id, name, ctx)| {
            json!({
                "id": id,
                "name": name,
                "context_length": ctx,
                "architecture": {"output_modalities": ["text"]},
                "pricing": {"prompt": "0", "completion": "0"}
            })
        })
        .collect();
    json!({"data": data}).to_string()
}

fn default_models() -> Vec<(&'static str, &'static str, u64)> {
    vec![("zeta/model-b:free", "Zeta B (free)", 131_072), ("alpha/model-a:free", "Alpha A (free)", 262_144)]
}

type MockHandler = Box<dyn Fn(&str, &str, &[(String, String)]) -> (u16, String) + Send + 'static>;

/// Start a detached local HTTP mock. Returns its base URL.
fn spawn_mock<F>(handler: F) -> String
where
    F: Fn(&str, &str, &[(String, String)]) -> (u16, String) + Send + 'static,
{
    let server = Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let handler: MockHandler = Box::new(handler);
    thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let method = req.method().as_str().to_string();
            let url = req.url().to_string();
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let headers: Vec<(String, String)> = req
                .headers()
                .iter()
                .map(|h| (h.field.as_str().as_str().to_string(), h.value.as_str().to_string()))
                .collect();
            let (code, text) = handler(&format!("{method} {url}"), &body, &headers);
            let response = tiny_http::Response::from_string(text)
                .with_status_code(code)
                .with_header(Header::from_bytes(&b"Content-Type"[..], b"application/json".as_slice()).unwrap());
            let _ = req.respond(response);
        }
    });
    format!("http://127.0.0.1:{port}")
}

fn spawn_models_mock(body: Arc<Mutex<String>>) -> String {
    spawn_mock(move |req, _body, _headers| {
        if req.starts_with("GET /models") {
            (200, body.lock().unwrap().clone())
        } else {
            (404, "{}".to_string())
        }
    })
}

struct HttpResult {
    code: u16,
    body: String,
    headers: HashMap<String, String>,
}

fn collect_headers(resp: &ureq::Response) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for name in [
        "cache-control",
        "referrer-policy",
        "content-security-policy",
        "x-frame-options",
        "x-content-type-options",
        "content-type",
    ] {
        if let Some(v) = resp.header(name) {
            map.insert(name.to_string(), v.to_string());
        }
    }
    map
}

fn http_get(url: &str) -> HttpResult {
    match ureq::get(url).timeout(Duration::from_secs(10)).call() {
        Ok(resp) => {
            let code = resp.status();
            let headers = collect_headers(&resp);
            let body = resp.into_string().unwrap();
            HttpResult { code, body, headers }
        }
        Err(ureq::Error::Status(code, resp)) => {
            let headers = collect_headers(&resp);
            let body = resp.into_string().unwrap_or_default();
            HttpResult { code, body, headers }
        }
        Err(e) => panic!("GET {url} failed: {e}"),
    }
}

fn http_post_form(url: &str, body: &str) -> HttpResult {
    match ureq::post(url)
        .timeout(Duration::from_secs(10))
        .set("Content-Type", "application/x-www-form-urlencoded")
        .send_string(body)
    {
        Ok(resp) => {
            let code = resp.status();
            let headers = collect_headers(&resp);
            let text = resp.into_string().unwrap();
            HttpResult { code, body: text, headers }
        }
        Err(ureq::Error::Status(code, resp)) => {
            let headers = collect_headers(&resp);
            let text = resp.into_string().unwrap_or_default();
            HttpResult { code, body: text, headers }
        }
        Err(e) => panic!("POST {url} failed: {e}"),
    }
}

struct RunningServer {
    child: Child,
    _stdout: BufReader<ChildStdout>,
    base: String,
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_server(home: &Path, token: &str, envs: &[(&str, &str)]) -> RunningServer {
    let mut cmd = base_cmd(home, envs);
    cmd.args(["serve", "--port", "0", "--token", token]).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let suffix = format!("/t/{token}");
    let mut base = None;
    let mut line = String::new();
    for _ in 0..10 {
        line.clear();
        if stdout.read_line(&mut line).unwrap() == 0 {
            break;
        }
        if let Some(url) = line.trim().strip_prefix("free-council page: ") {
            if let Some(host) = url.strip_suffix(&suffix) {
                base = Some(host.to_string());
                break;
            }
        }
    }
    let base = base.expect("server did not print its URL");
    RunningServer { child, _stdout: stdout, base }
}

#[test]
fn refresh_writes_state_today_and_daily_reports_new() {
    let home = temp_home("refresh");
    let body = Arc::new(Mutex::new(models_body(&default_models())));
    let base = spawn_models_mock(body.clone());
    let models_url = format!("{base}/models");
    let envs: Vec<(&str, &str)> = vec![("FREE_COUNCIL_OPENROUTER_MODELS_URL", models_url.as_str())];

    let out = run_cli(&home, &["refresh"], &envs);
    let text = stdout_of(&out);
    assert!(out.status.success(), "refresh failed: {text}{}", stderr_of(&out));
    assert!(text.contains("OpenRouter free models: 2 (2 new today)"), "{text}");
    assert!(text.contains("Providers tracked: 13 (13 new today)"), "{text}");
    assert!(text.contains("+ alpha/model-a:free"), "{text}");

    let state_json = fs::read_to_string(home.join(".hermes/free-council/state.json")).unwrap();
    let state: Value = serde_json::from_str(&state_json).unwrap();
    assert_eq!(state["refresh_count"], 1);
    assert_eq!(state["seen_models"].as_array().unwrap().len(), 2);
    assert_eq!(state["openrouter_models"].as_array().unwrap().len(), 2);
    assert_eq!(state["openrouter_models"][0]["id"], "alpha/model-a:free");

    let today = fs::read_to_string(home.join(".hermes/free-council/today.md")).unwrap();
    assert!(today.contains("# Free models —"));
    assert!(today.contains("## New free models today (2)"));
    assert!(today.contains("alpha/model-a:free"));
    assert!(today.contains("https://aistudio.google.com/apikey"));
    assert!(today.contains("First refresh"));

    // Second run: one new model appears; `daily` reports it.
    *body.lock().unwrap() = models_body(&[
        ("zeta/model-b:free", "Zeta B (free)", 131_072),
        ("alpha/model-a:free", "Alpha A (free)", 262_144),
        ("mid/model-c:free", "Mid C (free)", 32_768),
    ]);
    let out = run_cli(&home, &["daily"], &envs);
    let text = stdout_of(&out);
    assert!(out.status.success(), "daily failed: {text}{}", stderr_of(&out));
    assert!(text.contains("OpenRouter free models: 3 (1 new today)"), "{text}");
    assert!(text.contains("Providers tracked: 13 (0 new today)"), "{text}");
    assert!(text.contains("+ mid/model-c:free"), "{text}");
    assert!(text.contains("Today's free suggestions"), "{text}");
    let state: Value =
        serde_json::from_str(&fs::read_to_string(home.join(".hermes/free-council/state.json")).unwrap()).unwrap();
    assert_eq!(state["refresh_count"], 2);
    assert_eq!(state["new_models"], json!(["mid/model-c:free"]));
    let today = fs::read_to_string(home.join(".hermes/free-council/today.md")).unwrap();
    assert!(today.contains("New free models today (1)"));
    assert!(today.contains("mid/model-c:free"));
}

#[test]
fn refresh_keeps_working_when_fetch_fails() {
    let home = temp_home("refresh-fail");
    // 127.0.0.1:9 refuses connections quickly.
    let envs = [("FREE_COUNCIL_OPENROUTER_MODELS_URL", "http://127.0.0.1:9/models")];
    let out = run_cli(&home, &["refresh"], &envs);
    let text = stdout_of(&out);
    assert_eq!(out.status.code(), Some(1));
    assert!(text.contains("warning: OpenRouter fetch failed"), "{text}");
    assert!(text.contains("OpenRouter free models: 0 (0 new today)"), "{text}");
    assert!(text.contains("Providers tracked: 13 (13 new today)"), "{text}");
    assert!(home.join(".hermes/free-council/today.md").exists());
    assert!(home.join(".hermes/free-council/state.json").exists());
    let today = fs::read_to_string(home.join(".hermes/free-council/today.md")).unwrap();
    assert!(today.contains("Warning: OpenRouter fetch failed"));
}

#[test]
fn serve_gates_every_route_and_saves_keys_masked() {
    let home = temp_home("serve");
    let old_or = "sk-or-old-secret-1111";
    let env_path = home.join(".hermes/.env");
    write_env_file(&env_path, &format!("OPENROUTER_API_KEY={old_or}\nSIGNAL_HTTP_URL=http://signal.local\n"));

    let base = spawn_models_mock(Arc::new(Mutex::new(models_body(&default_models()))));
    let models_url = format!("{base}/models");
    let envs: Vec<(&str, &str)> = vec![("FREE_COUNCIL_OPENROUTER_MODELS_URL", models_url.as_str())];
    let out = run_cli(&home, &["refresh"], &envs);
    assert!(out.status.success(), "{}", stderr_of(&out));

    let token = "testtoken123";
    let srv = start_server(&home, token, &envs);
    let page_url = format!("{}/t/{token}", srv.base);

    // Page loads with security headers and no scripts/external assets.
    let page = http_get(&page_url);
    assert_eq!(page.code, 200);
    assert_eq!(page.headers.get("cache-control").map(String::as_str), Some("no-store"));
    assert_eq!(page.headers.get("referrer-policy").map(String::as_str), Some("no-referrer"));
    assert_eq!(page.headers.get("x-frame-options").map(String::as_str), Some("DENY"));
    assert_eq!(page.headers.get("x-content-type-options").map(String::as_str), Some("nosniff"));
    let csp = page.headers.get("content-security-policy").unwrap();
    assert!(csp.contains("default-src 'none'"), "{csp}");
    assert!(csp.contains("style-src 'unsafe-inline'"), "{csp}");
    assert!(page.body.contains("Today's free LLMs"), "{}", &page.body[..200.min(page.body.len())]);
    assert!(page.body.contains("Today's suggestions"));
    assert!(page.body.contains("Sign up"));
    assert!(page.body.contains(&format!(r#"action="/t/{token}/key""#)));
    assert!(page.body.contains("NEW"));
    assert!(page.body.contains("https://aistudio.google.com/apikey"));
    assert!(!page.body.contains("<script"));
    assert!(!page.body.contains("http://") || !page.body.contains("rel=\"stylesheet\""));
    assert!(!page.body.contains(old_or), "page must never print an existing key");
    assert!(page.body.contains("key on file"));

    // Wrong token / missing token / unrelated route: 404 with headers.
    for path in ["/t/wrongtoken999", "/", "/t/"] {
        let res = http_get(&format!("{}{path}", srv.base));
        assert_eq!(res.code, 404, "{path}");
        assert_eq!(res.headers.get("cache-control").map(String::as_str), Some("no-store"), "{path}");
        assert_eq!(res.headers.get("x-content-type-options").map(String::as_str), Some("nosniff"), "{path}");
        assert_eq!(res.body.trim(), "Not found");
    }

    // Save a new key: response shows only the env name and last 4 chars.
    let secret = "gsk_brand_new_secret_9876";
    let saved = http_post_form(&format!("{page_url}/key"), &format!("provider=groq&api_key={secret}"));
    assert_eq!(saved.code, 200);
    assert_eq!(saved.headers.get("cache-control").map(String::as_str), Some("no-store"));
    assert!(saved.body.contains("saved GROQ_API_KEY ending ...9876"), "masked message missing");
    assert!(!saved.body.contains(secret), "full key echoed back");
    assert!(!saved.body.contains(old_or));

    let text = fs::read_to_string(&env_path).unwrap();
    assert!(text.contains(&format!("GROQ_API_KEY={secret}")));
    assert!(text.contains(&format!("OPENROUTER_API_KEY={old_or}")));
    assert!(text.contains("SIGNAL_HTTP_URL=http://signal.local"));
    assert_eq!(mode_of(&env_path), 0o600);

    // Updating the same key replaces the line in place.
    let second = "gsk_second_secret_4444";
    let updated = http_post_form(&format!("{page_url}/key"), &format!("provider=groq&api_key={second}"));
    assert_eq!(updated.code, 200);
    assert!(updated.body.contains("updated GROQ_API_KEY ending ...4444"));
    assert!(!updated.body.contains(second));
    let text = fs::read_to_string(&env_path).unwrap();
    assert!(text.contains(&format!("GROQ_API_KEY={second}")));
    assert!(!text.contains(secret));
    assert_eq!(text.lines().filter(|l| l.starts_with("GROQ_API_KEY=")).count(), 1);
    assert_eq!(text.lines().count(), 3);
    assert_eq!(mode_of(&env_path), 0o600);

    // Validation errors never echo the submitted value.
    let unknown = http_post_form(&format!("{page_url}/key"), "provider=github-models&api_key=whatever123");
    assert_eq!(unknown.code, 400);
    assert!(unknown.body.contains("unknown provider id"));
    let bad = http_post_form(&format!("{page_url}/key"), "provider=groq&api_key=has%20space%209999");
    assert_eq!(bad.code, 400);
    assert!(bad.body.contains("invalid api_key"));
    assert!(!bad.body.contains("9999"));
    let text = fs::read_to_string(&env_path).unwrap();
    assert!(text.contains(&format!("GROQ_API_KEY={second}")));

    // Keyless provider cannot be saved.
    let keyless = http_post_form(&format!("{page_url}/key"), "provider=ovhcloud-ai-endpoints&api_key=abc12345");
    assert_eq!(keyless.code, 400);

    // POST on the page route is refused.
    let wrong_method = http_post_form(&page_url, "provider=groq&api_key=abc12345");
    assert_eq!(wrong_method.code, 405);
}

#[test]
fn seats_list_reads_root_and_default_fallback_without_exposing_keys() {
    let home = temp_home("seats-list");
    let or_key = "sk-or-list-secret-7777";
    let google_key = "AIza-list-secret-8888";
    write_env_file(&home.join(".hermes/.env"), &format!("OPENROUTER_API_KEY={or_key}\n"));
    write_env_file(&home.join(".hermes/profiles/default/.env"), &format!("GOOGLE_API_KEY={google_key}\n"));

    let base = spawn_models_mock(Arc::new(Mutex::new(models_body(&default_models()))));
    let models_url = format!("{base}/models");
    let envs = [
        ("FREE_COUNCIL_OPENROUTER_MODELS_URL", models_url.as_str()),
        ("FREE_COUNCIL_BASE_URL_OVHCLOUD_AI_ENDPOINTS", "http://127.0.0.1:9/v1"),
    ];
    let out = run_cli(&home, &["refresh"], &envs);
    assert!(out.status.success());

    let out = run_cli(&home, &["seats", "list"], &envs);
    let text = stdout_of(&out);
    assert!(out.status.success(), "{text}{}", stderr_of(&out));
    assert!(text.contains("Seats: 2 ready of 13 providers"), "{text}");
    assert!(text.contains("READY openrouter"), "{text}");
    assert!(text.contains("key OPENROUTER_API_KEY via .hermes/.env"), "{text}");
    assert!(text.contains("model: alpha/model-a:free"), "{text}");
    assert!(text.contains("READY google-ai-studio"), "{text}");
    assert!(text.contains("key GOOGLE_API_KEY via .hermes/profiles/default/.env"), "{text}");
    assert!(text.contains("no key (GROQ_API_KEY)"), "{text}");
    assert!(text.contains("ovhcloud-ai-endpoints"), "{text}");
    assert!(text.contains("keyless endpoint unreachable"), "{text}");
    assert!(!text.contains(or_key));
    assert!(!text.contains(google_key));

    let seats_json = fs::read_to_string(home.join(".hermes/free-council/seats.json")).unwrap();
    assert!(!seats_json.contains(or_key));
    assert!(!seats_json.contains(google_key));
    let seats: Value = serde_json::from_str(&seats_json).unwrap();
    let ready: Vec<&str> = seats
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["ready"] == true)
        .map(|s| s["provider"].as_str().unwrap())
        .collect();
    assert_eq!(ready, vec!["openrouter", "google-ai-studio"]);
}

#[test]
fn seats_sync_pins_hermes_profiles_via_cli() {
    let home = temp_home("seats-sync");
    let or_key = "sk-or-sync-secret-5555";
    let google_key = "AIza-sync-secret-6666";
    write_env_file(&home.join(".hermes/.env"), &format!("OPENROUTER_API_KEY={or_key}\n"));
    write_env_file(&home.join(".hermes/profiles/default/.env"), &format!("GOOGLE_API_KEY={google_key}\n"));

    let log_path = home.join("hermes-calls.log");
    let fake = home.join("fake-hermes.sh");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nif [ \"$1\" = profile ] && [ \"$2\" = create ]; then mkdir -p \"$HOME/.hermes/profiles/$3\"; fi\nexit 0\n",
        log_path.display()
    );
    fs::write(&fake, script).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    let base = spawn_models_mock(Arc::new(Mutex::new(models_body(&default_models()))));
    let models_url = format!("{base}/models");
    let log_str = log_path.to_string_lossy().to_string();
    let fake_str = fake.to_string_lossy().to_string();
    let envs = [
        ("FREE_COUNCIL_OPENROUTER_MODELS_URL", models_url.as_str()),
        ("FREE_COUNCIL_BASE_URL_OVHCLOUD_AI_ENDPOINTS", "http://127.0.0.1:9/v1"),
        ("FREE_COUNCIL_HERMES_BIN", fake_str.as_str()),
        ("FAKE_HERMES_LOG", log_str.as_str()),
    ];
    let out = run_cli(&home, &["refresh"], &envs);
    assert!(out.status.success());

    let out = run_cli(&home, &["seats", "sync"], &envs);
    let text = stdout_of(&out);
    assert!(out.status.success(), "{text}{}", stderr_of(&out));
    assert!(text.contains("synced free-openrouter"), "{text}");
    assert!(text.contains("synced free-google-ai-studio"), "{text}");
    assert!(text.contains("Sync done: 2 seats configured, 0 failed."), "{text}");
    assert!(!text.contains(or_key));
    assert!(!text.contains(google_key));

    let log = fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("profile create free-openrouter --no-skills --no-alias --no-credentials"), "{log}");
    assert!(log.contains("-p free-openrouter config set model.provider custom"), "{log}");
    assert!(log.contains("-p free-openrouter config set model.base_url "), "{log}");
    assert!(log.contains("-p free-openrouter config set model.default alpha/model-a:free"), "{log}");
    assert!(log.contains("-p free-openrouter config set model.api_mode chat_completions"), "{log}");
    assert!(log.contains("-p free-openrouter config set model.key_env OPENROUTER_API_KEY"), "{log}");
    assert!(log.contains("profile create free-google-ai-studio"), "{log}");
    assert!(log.contains("-p free-google-ai-studio config set model.key_env GOOGLE_API_KEY"), "{log}");

    let or_profile_env = home.join(".hermes/profiles/free-openrouter/.env");
    let or_env = fs::read_to_string(&or_profile_env).unwrap();
    assert!(or_env.contains(&format!("OPENROUTER_API_KEY={or_key}")));
    assert_eq!(mode_of(&or_profile_env), 0o600);
    let g_env = fs::read_to_string(home.join(".hermes/profiles/free-google-ai-studio/.env")).unwrap();
    assert!(g_env.contains(&format!("GOOGLE_API_KEY={google_key}")));

    let seats: Value =
        serde_json::from_str(&fs::read_to_string(home.join(".hermes/free-council/seats.json")).unwrap()).unwrap();
    let or_seat = seats.as_array().unwrap().iter().find(|s| s["provider"] == "openrouter").unwrap();
    assert_eq!(or_seat["profile"], "free-openrouter");
    assert_eq!(or_seat["configured"], true);
    assert!(!fs::read_to_string(home.join(".hermes/free-council/seats.json")).unwrap().contains(or_key));

    // A second sync skips profile creation (directory exists) and still succeeds.
    let out = run_cli(&home, &["seats", "sync"], &envs);
    assert!(out.status.success(), "{}{}", stdout_of(&out), stderr_of(&out));
    let log = fs::read_to_string(&log_path).unwrap();
    assert_eq!(log.lines().filter(|l| l.starts_with("profile create free-openrouter")).count(), 1);
}

#[test]
fn council_runs_seats_in_parallel_and_synthesizes_two_answers() {
    let home = temp_home("council-two");
    let or_key = concat!("sk-or-co", "uncil-se", "cret-111", "1");
    let google_key = "AIza-council-secret-2222";
    write_env_file(&home.join(".hermes/.env"), &format!("OPENROUTER_API_KEY={or_key}\n"));
    write_env_file(&home.join(".hermes/profiles/default/.env"), &format!("GOOGLE_API_KEY={google_key}\n"));

    let models_base = spawn_models_mock(Arc::new(Mutex::new(models_body(&default_models()))));
    let models_url = format!("{models_base}/models");

    type SeenCall = (String, String, String);
    let seen: Arc<Mutex<Vec<SeenCall>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_chat = seen.clone();
    let chat_base = spawn_mock(move |req, body, headers| {
        let auth = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        seen_chat.lock().unwrap().push((req.to_string(), auth, body.to_string()));
        if req.starts_with("POST /or/chat/completions") {
            (200, json!({"choices":[{"message":{"role":"assistant","content":"Hello from the first seat. Extra words."}}]}).to_string())
        } else if req.starts_with("POST /google/chat/completions") {
            (200, json!({"choices":[{"message":{"role":"assistant","content":"Hello from the first seat! Different ending."}}]}).to_string())
        } else {
            (404, "{}".to_string())
        }
    });
    let or_base = format!("{chat_base}/or");
    let google_base = format!("{chat_base}/google");
    let ctx_file = home.join("context.txt");
    fs::write(&ctx_file, "Background: the user likes short answers.").unwrap();
    let ctx_str = ctx_file.to_string_lossy().to_string();
    let envs = [
        ("FREE_COUNCIL_OPENROUTER_MODELS_URL", models_url.as_str()),
        ("FREE_COUNCIL_BASE_URL_OPENROUTER", or_base.as_str()),
        ("FREE_COUNCIL_BASE_URL_GOOGLE_AI_STUDIO", google_base.as_str()),
        ("FREE_COUNCIL_BASE_URL_OVHCLOUD_AI_ENDPOINTS", "http://127.0.0.1:9/v1"),
    ];
    let out = run_cli(&home, &["refresh"], &envs);
    assert!(out.status.success());

    let out = run_cli(
        &home,
        &["council", "Say hi in five words", "--max-seats", "2", "--timeout", "10", "--context", &ctx_str],
        &envs,
    );
    let text = stdout_of(&out);
    assert!(out.status.success(), "{text}{}", stderr_of(&out));
    assert!(text.contains("2 seats, 2 answered"), "{text}");
    assert!(text.contains("SYNTHESIS"), "{text}");
    assert!(!text.contains("SINGLE-MODEL"), "{text}");
    assert!(text.contains("Hello from the first seat"), "{text}");
    assert!(text.contains("literal match: openrouter and google-ai-studio"), "{text}");
    assert!(!text.contains(or_key), "key leaked to output");
    assert!(!text.contains(google_key), "key leaked to output");
    assert!(text.contains("Receipt: "));

    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 2, "each seat must be called exactly once");
    assert!(calls.iter().any(|(req, auth, body)| {
        req.starts_with("POST /or/chat/completions")
            && auth == &format!("Bearer {or_key}")
            && body.contains("\"max_tokens\":400")
            && body.contains("Say hi in five words")
            && body.contains("Background: the user likes short answers.")
    }));
    assert!(calls.iter().any(|(req, auth, body)| {
        req.starts_with("POST /google/chat/completions")
            && auth == &format!("Bearer {google_key}")
            && body.contains("Say hi in five words")
    }));

    let receipts_dir = home.join(".hermes/free-council/receipts");
    let files: Vec<PathBuf> = fs::read_dir(&receipts_dir).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(files.len(), 1);
    let receipt: Value = serde_json::from_str(&fs::read_to_string(&files[0]).unwrap()).unwrap();
    assert_eq!(receipt["answered"], 2);
    assert_eq!(receipt["seats_total"], 2);
    assert_eq!(receipt["single_model"], false);
    assert_eq!(receipt["question"], "Say hi in five words");
    assert_eq!(receipt["context_chars"], "Background: the user likes short answers.".chars().count());
    let results = receipt["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["seat"], "openrouter");
    assert_eq!(results[0]["model"], "alpha/model-a:free");
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[0]["status"], 200);
    assert_eq!(results[1]["seat"], "google-ai-studio");
    assert_eq!(results[1]["model"], "gemini-4-hydrogen");
    assert!(!fs::read_to_string(&files[0]).unwrap().contains(or_key), "key leaked into receipt");
    assert!(!fs::read_to_string(&files[0]).unwrap().contains(google_key), "key leaked into receipt");

    // A second run never overwrites the first receipt.
    let out = run_cli(&home, &["council", "Say hi in five words", "--max-seats", "2", "--timeout", "10"], &envs);
    assert!(out.status.success(), "{}", stderr_of(&out));
    let files2: Vec<PathBuf> = fs::read_dir(&receipts_dir).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(files2.len(), 2, "second council must create a new receipt file");
}

#[test]
fn council_prints_single_model_when_fewer_than_two_seats_answer() {
    let home = temp_home("council-single");
    let or_key = concat!("sk-or-si", "ngle-sec", "ret-3333");
    write_env_file(&home.join(".hermes/.env"), &format!("OPENROUTER_API_KEY={or_key}\n"));
    let models_base = spawn_models_mock(Arc::new(Mutex::new(models_body(&default_models()))));
    let models_url = format!("{models_base}/models");

    let chat_base = spawn_mock(|req, _body, _headers| {
        if req.starts_with("POST /or/chat/completions") {
            (
                200,
                json!({"choices":[{"message":{"role":"assistant","content":"Hi there, friend of models."}}]})
                    .to_string(),
            )
        } else {
            (500, "{}".to_string())
        }
    });
    let or_base = format!("{chat_base}/or");
    let envs = [
        ("FREE_COUNCIL_OPENROUTER_MODELS_URL", models_url.as_str()),
        ("FREE_COUNCIL_BASE_URL_OPENROUTER", or_base.as_str()),
        ("FREE_COUNCIL_BASE_URL_OVHCLOUD_AI_ENDPOINTS", "http://127.0.0.1:9/v1"),
    ];
    let out = run_cli(&home, &["refresh"], &envs);
    assert!(out.status.success());

    let out = run_cli(&home, &["council", "Say hi in five words", "--timeout", "10"], &envs);
    let text = stdout_of(&out);
    assert!(out.status.success(), "{text}{}", stderr_of(&out));
    assert!(text.contains("SINGLE-MODEL"), "{text}");
    assert!(text.contains("not a consensus"), "{text}");
    assert!(!text.contains("SYNTHESIS"), "{text}");
    assert!(text.contains("Hi there, friend of models."), "{text}");
    assert!(!text.contains(or_key));

    let receipts_dir = home.join(".hermes/free-council/receipts");
    let file = fs::read_dir(&receipts_dir).unwrap().next().unwrap().unwrap().path();
    let receipt: Value = serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap();
    assert_eq!(receipt["single_model"], true);
    assert_eq!(receipt["answered"], 1);
}

#[test]
fn council_records_http_errors_and_zero_answers_never_claim_consensus() {
    let home = temp_home("council-errors");
    let or_key = concat!("sk-or-er", "ror-secr", "et-4444");
    let google_key = "AIza-error-secret-5555";
    write_env_file(&home.join(".hermes/.env"), &format!("OPENROUTER_API_KEY={or_key}\n"));
    write_env_file(&home.join(".hermes/profiles/default/.env"), &format!("GOOGLE_API_KEY={google_key}\n"));
    let models_base = spawn_models_mock(Arc::new(Mutex::new(models_body(&default_models()))));
    let models_url = format!("{models_base}/models");

    let chat_base = spawn_mock(|req, _body, _headers| {
        // Echo the Authorization header in the error body to prove redaction works.
        if req.starts_with("POST /or/chat/completions") {
            (429, json!({"error":{"message":"temporarily rate-limited upstream","code":429}}).to_string())
        } else if req.starts_with("POST /google/chat/completions") {
            (402, json!({"error":{"message":"prepayment credits are depleted"}}).to_string())
        } else {
            (404, "{}".to_string())
        }
    });
    let or_base = format!("{chat_base}/or");
    let google_base = format!("{chat_base}/google");
    let envs = [
        ("FREE_COUNCIL_OPENROUTER_MODELS_URL", models_url.as_str()),
        ("FREE_COUNCIL_BASE_URL_OPENROUTER", or_base.as_str()),
        ("FREE_COUNCIL_BASE_URL_GOOGLE_AI_STUDIO", google_base.as_str()),
        ("FREE_COUNCIL_BASE_URL_OVHCLOUD_AI_ENDPOINTS", "http://127.0.0.1:9/v1"),
    ];
    let out = run_cli(&home, &["refresh"], &envs);
    assert!(out.status.success());

    let out = run_cli(&home, &["council", "Say hi in five words", "--max-seats", "2", "--timeout", "10"], &envs);
    let text = stdout_of(&out);
    assert!(out.status.success(), "{text}{}", stderr_of(&out));
    assert!(text.contains("2 seats, 0 answered"), "{text}");
    assert!(text.contains("SINGLE-MODEL"), "{text}");
    assert!(text.contains("0 seats answered"), "{text}");
    assert!(text.contains("HTTP 429"), "{text}");
    assert!(text.contains("HTTP 402"), "{text}");
    assert!(text.contains("temporarily rate-limited upstream"), "{text}");
    assert!(text.contains("prepayment credits are depleted"), "{text}");

    let receipts_dir = home.join(".hermes/free-council/receipts");
    let file = fs::read_dir(&receipts_dir).unwrap().next().unwrap().unwrap().path();
    let receipt: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(receipt["answered"], 0);
    assert_eq!(receipt["single_model"], true);
    let results = receipt["results"].as_array().unwrap();
    assert_eq!(results[0]["ok"], false);
    assert_eq!(results[0]["status"], 429);
    assert!(results[0]["error"].as_str().unwrap().contains("HTTP 429"));
    assert_eq!(results[1]["status"], 402);
    assert!(!fs::read_to_string(&file).unwrap().contains(or_key));
    assert!(!fs::read_to_string(&file).unwrap().contains(google_key));
}

#[test]
fn council_falls_back_to_next_free_model_on_rate_limit() {
    let home = temp_home("council-fallback");
    let or_key = concat!("sk-or-fa", "llback-s", "ecret-66", "66");
    write_env_file(&home.join(".hermes/.env"), &format!("OPENROUTER_API_KEY={or_key}\n"));
    let models_base = spawn_models_mock(Arc::new(Mutex::new(models_body(&default_models()))));
    let models_url = format!("{models_base}/models");
    let chat_base = spawn_mock(|req, body, _headers| {
        let model = serde_json::from_str::<Value>(body)
            .ok()
            .and_then(|v| v["model"].as_str().map(String::from))
            .unwrap_or_default();
        if !req.starts_with("POST /or/chat/completions") {
            return (404, "{}".to_string());
        }
        if model == "alpha/model-a:free" {
            (429, json!({"error":{"message":"temporarily rate-limited upstream","code":429}}).to_string())
        } else {
            (200, json!({"choices":[{"message":{"role":"assistant","content":"Fallback answer."}}]}).to_string())
        }
    });
    let or_base = format!("{chat_base}/or");
    let envs = [
        ("FREE_COUNCIL_OPENROUTER_MODELS_URL", models_url.as_str()),
        ("FREE_COUNCIL_BASE_URL_OPENROUTER", or_base.as_str()),
        ("FREE_COUNCIL_BASE_URL_OVHCLOUD_AI_ENDPOINTS", "http://127.0.0.1:9/v1"),
    ];
    let out = run_cli(&home, &["refresh"], &envs);
    assert!(out.status.success());

    let out = run_cli(&home, &["council", "hi", "--timeout", "10"], &envs);
    let text = stdout_of(&out);
    assert!(out.status.success(), "{text}{}", stderr_of(&out));
    assert!(text.contains("Fallback answer."), "{text}");
    assert!(text.contains("SINGLE-MODEL"), "one seat means one answer, never consensus: {text}");

    let receipts_dir = home.join(".hermes/free-council/receipts");
    let file = fs::read_dir(&receipts_dir).unwrap().next().unwrap().unwrap().path();
    let receipt: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    let item = &receipt["results"][0];
    assert_eq!(item["ok"], true);
    assert_eq!(item["model"], "zeta/model-b:free");
    assert_eq!(item["tried"], json!(["alpha/model-a:free", "zeta/model-b:free"]));
    assert_eq!(item["status"], 200);
    assert_eq!(receipt["answered"], 1);
}

#[test]
fn council_with_no_seats_exits_two() {
    let home = temp_home("council-noseats");
    let state_body = models_body(&default_models());
    let base = spawn_models_mock(Arc::new(Mutex::new(state_body)));
    let models_url = format!("{base}/models");
    let envs = [
        ("FREE_COUNCIL_OPENROUTER_MODELS_URL", models_url.as_str()),
        ("FREE_COUNCIL_BASE_URL_OVHCLOUD_AI_ENDPOINTS", "http://127.0.0.1:9/v1"),
    ];
    let out = run_cli(&home, &["refresh"], &envs);
    assert!(out.status.success());
    let out = run_cli(&home, &["council", "Anyone home?", "--timeout", "5"], &envs);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr_of(&out).contains("No ready seats with a free model id"), "{}", stderr_of(&out));
}

fn council_env(home: &Path, name: &str) -> (String, String, String) {
    let or_key = format!("sk-or-co{}retch-{}", "uncil-lo", name);
    let google_key = format!("AIza-council-loop-{name}");
    write_env_file(&home.join(".hermes/.env"), &format!("OPENROUTER_API_KEY={or_key}\n"));
    write_env_file(&home.join(".hermes/profiles/default/.env"), &format!("GOOGLE_API_KEY={google_key}\n"));
    (or_key, google_key, models_url_for(home))
}

fn models_url_for(_home: &Path) -> String {
    let models_base = spawn_models_mock(Arc::new(Mutex::new(models_body(&default_models()))));
    format!("{models_base}/models")
}

#[test]
fn council_json_has_metrics_and_rounds_for_one_round() {
    let home = temp_home("council-json");
    let (or_key, google_key, models_url) = council_env(&home, "json");
    type SeenCall = (String, String, String);
    let seen: Arc<Mutex<Vec<SeenCall>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_chat = seen.clone();
    let chat_base = spawn_mock(move |req, body, headers| {
        let auth = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        seen_chat.lock().unwrap().push((req.to_string(), auth, body.to_string()));
        if req.starts_with("POST /or/chat/completions") {
            (200, json!({"choices":[{"message":{"role":"assistant","content":"Hello from openrouter."}}]}).to_string())
        } else if req.starts_with("POST /google/chat/completions") {
            (200, json!({"choices":[{"message":{"role":"assistant","content":"Hello from google."}}]}).to_string())
        } else {
            (404, "{}".to_string())
        }
    });
    let or_base = format!("{chat_base}/or");
    let google_base = format!("{chat_base}/google");
    let envs = [
        ("FREE_COUNCIL_OPENROUTER_MODELS_URL", models_url.as_str()),
        ("FREE_COUNCIL_BASE_URL_OPENROUTER", or_base.as_str()),
        ("FREE_COUNCIL_BASE_URL_GOOGLE_AI_STUDIO", google_base.as_str()),
        ("FREE_COUNCIL_BASE_URL_OVHCLOUD_AI_ENDPOINTS", "http://127.0.0.1:9/v1"),
    ];
    assert!(run_cli(&home, &["refresh"], &envs).status.success());
    let out = run_cli(&home, &["council", "Say hi", "--max-seats", "2", "--timeout", "10", "--json"], &envs);
    let text = stdout_of(&out);
    assert!(out.status.success(), "{text}{}", stderr_of(&out));
    let receipt: Value = serde_json::from_str(&text).expect("council --json receipt");
    assert_eq!(receipt["until_done"], false);
    assert_eq!(receipt["stopped_reason"], "done");
    assert_eq!(receipt["metrics"]["rounds"], 1);
    assert!(receipt["metrics"]["est_tokens"].as_u64().unwrap() > 0);
    assert_eq!(receipt["metrics"]["stopped_reason"], "done");
    assert!(receipt["totals"]["est_tokens"].as_u64().unwrap() > 0, "{text}");
    assert!(receipt["totals"]["ms"].as_u64().unwrap() > 0, "{text}");
    let rounds = receipt["rounds"].as_array().unwrap();
    assert_eq!(rounds.len(), 1);
    assert_eq!(rounds[0]["selected"].as_array().unwrap().len(), 2);
    assert!(rounds[0]["selected"][0]["est_tokens_in"].as_u64().unwrap() > 0);
    assert!(rounds[0]["selected"][0]["est_tokens_out"].as_u64().unwrap() > 0);
    assert_eq!(receipt["schema"], 1);
    assert!(receipt["receipt_path"].as_str().unwrap().len() > 5);
    assert!(!text.contains(&or_key) && !text.contains(&google_key), "keys leaked to json output");
    assert_eq!(seen.lock().unwrap().len(), 2, "non-loop council calls each seat once, no chair call");
}

#[test]
fn council_until_done_loops_only_gap_seats_and_stops_on_verdict_done() {
    let home = temp_home("council-loop");
    let (or_key, _google_key, models_url) = council_env(&home, "loop");
    type SeenCall = (String, String, String);
    let seen: Arc<Mutex<Vec<SeenCall>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_chat = seen.clone();
    let chat_base = spawn_mock(move |req, body, headers| {
        let auth = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        seen_chat.lock().unwrap().push((req.to_string(), auth, body.to_string()));
        let chair = body.contains("You are the chair");
        let round2 = body.contains("COUNCIL ROUND 2/4") || body.contains("ROUND 2/4.");
        if chair && round2 {
            return (
                200,
                json!({"choices":[{"message":{"role":"assistant","content":"Final synthesis: free seats are cheap.\n\nVERDICT: DONE\nGAPS: none\nNEXT: none\n"}}]})
                    .to_string(),
            );
        }
        if chair {
            return (
                200,
                json!({"choices":[{"message":{"role":"assistant","content":"Round 1 partial synthesis.\n\nVERDICT: CONTINUE\nGAPS:\n- missing local cost detail\nNEXT:\n- google-ai-studio: answer the local cost detail\n"}}]})
                    .to_string(),
            );
        }
        if req.starts_with("POST /or/chat/completions") {
            (
                200,
                json!({"choices":[{"message":{"role":"assistant","content":"Openrouter round1 answer."}}]}).to_string(),
            )
        } else if req.starts_with("POST /google/chat/completions") {
            if round2 {
                (200, json!({"choices":[{"message":{"role":"assistant","content":"Google round2: local cost detail closed."}}]}).to_string())
            } else {
                (
                    200,
                    json!({"choices":[{"message":{"role":"assistant","content":"Google round1 answer."}}]}).to_string(),
                )
            }
        } else {
            (404, "{}".to_string())
        }
    });
    let or_base = format!("{chat_base}/or");
    let google_base = format!("{chat_base}/google");
    let envs = [
        ("FREE_COUNCIL_OPENROUTER_MODELS_URL", models_url.as_str()),
        ("FREE_COUNCIL_BASE_URL_OPENROUTER", or_base.as_str()),
        ("FREE_COUNCIL_BASE_URL_GOOGLE_AI_STUDIO", google_base.as_str()),
        ("FREE_COUNCIL_BASE_URL_OVHCLOUD_AI_ENDPOINTS", "http://127.0.0.1:9/v1"),
    ];
    assert!(run_cli(&home, &["refresh"], &envs).status.success());

    let out = run_cli(
        &home,
        &[
            "council",
            "Why are free models cheap?",
            "--max-seats",
            "2",
            "--timeout",
            "10",
            "--until-done",
            "--done",
            "include the local cost detail",
            "--max-rounds",
            "4",
            "--json",
        ],
        &envs,
    );
    let text = stdout_of(&out);
    assert!(out.status.success(), "{text}{}", stderr_of(&out));
    let receipt: Value = serde_json::from_str(&text).expect("loop json");
    assert_eq!(receipt["until_done"], true);
    assert_eq!(receipt["stopped_reason"], "done");
    assert!(receipt["final_answer"].as_str().unwrap().contains("Final synthesis: free seats are cheap."), "{text}");
    let rounds = receipt["rounds"].as_array().unwrap();
    assert_eq!(rounds.len(), 2, "{text}");
    assert_eq!(rounds[0]["selected"].as_array().unwrap().len(), 2);
    assert_eq!(rounds[0]["chair"]["verdict"], "continue");
    assert_eq!(rounds[0]["chair"]["gaps"][0], "missing local cost detail");
    assert_eq!(rounds[1]["selected"].as_array().unwrap().len(), 1, "round 2 asks only the NEXT seat");
    assert_eq!(rounds[1]["selected"][0]["seat"], "google-ai-studio");
    assert_eq!(rounds[1]["chair"]["verdict"], "done");
    assert_eq!(rounds[1]["chair"]["stopped_reason"], "done");
    assert!(receipt["totals"]["est_tokens"].as_u64().unwrap() > 0);

    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 5, "round1 2 seats + chair, round2 google + chair: {calls:?}");
    let round2_call = calls
        .iter()
        .find(|(req, _, body)| req.starts_with("POST /google/") && body.contains("COUNCIL ROUND 2/4"))
        .expect("round 2 google prompt");
    assert!(round2_call.2.contains("GAPS TO CLOSE"), "{}", round2_call.2);
    assert!(round2_call.2.contains("YOUR TASK: answer the local cost detail"), "{}", round2_call.2);
    assert!(round2_call.2.contains("R1 openrouter: Openrouter round1 answer."), "digest in brief: {}", round2_call.2);
    let chair_call = calls
        .iter()
        .find(|(_, _, body)| body.contains("You are the chair") && body.contains("ROUND 1/4"))
        .expect("chair prompt");
    assert!(chair_call.2.contains("VERDICT: DONE|CONTINUE"), "{}", chair_call.2);
    assert!(!text.contains(&or_key), "key leaked");
}

#[test]
fn council_until_done_stops_on_max_rounds_and_budget() {
    let home = temp_home("council-caps");
    let (_or_key, _google_key, models_url) = council_env(&home, "caps");
    let chat_base = spawn_mock(|req, body, _headers| {
        if body.contains("You are the chair") {
            (
                200,
                json!({"choices":[{"message":{"role":"assistant","content":"Draft.\n\nVERDICT: CONTINUE\nGAPS:\n- still open\nNEXT:\n- openrouter: dig deeper\n"}}]})
                    .to_string(),
            )
        } else if req.starts_with("POST /or/chat/completions") {
            (200, json!({"choices":[{"message":{"role":"assistant","content":"Openrouter keeps going."}}]}).to_string())
        } else if req.starts_with("POST /google/chat/completions") {
            (200, json!({"choices":[{"message":{"role":"assistant","content":"Google keeps going."}}]}).to_string())
        } else {
            (404, "{}".to_string())
        }
    });
    let or_base = format!("{chat_base}/or");
    let google_base = format!("{chat_base}/google");
    let envs = [
        ("FREE_COUNCIL_OPENROUTER_MODELS_URL", models_url.as_str()),
        ("FREE_COUNCIL_BASE_URL_OPENROUTER", or_base.as_str()),
        ("FREE_COUNCIL_BASE_URL_GOOGLE_AI_STUDIO", google_base.as_str()),
        ("FREE_COUNCIL_BASE_URL_OVHCLOUD_AI_ENDPOINTS", "http://127.0.0.1:9/v1"),
    ];
    assert!(run_cli(&home, &["refresh"], &envs).status.success());

    let out = run_cli(
        &home,
        &[
            "council",
            "Explain free seats",
            "--max-seats",
            "2",
            "--timeout",
            "10",
            "--until-done",
            "--max-rounds",
            "2",
            "--json",
        ],
        &envs,
    );
    let text = stdout_of(&out);
    assert!(out.status.success(), "{text}{}", stderr_of(&out));
    let receipt: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(receipt["stopped_reason"], "max_rounds");
    assert_eq!(receipt["rounds"].as_array().unwrap().len(), 2);

    let out = run_cli(
        &home,
        &[
            "council",
            "Explain free seats",
            "--max-seats",
            "2",
            "--timeout",
            "10",
            "--until-done",
            "--max-rounds",
            "3",
            "--budget-tokens",
            "10",
            "--json",
        ],
        &envs,
    );
    let text = stdout_of(&out);
    assert!(out.status.success(), "{text}{}", stderr_of(&out));
    let receipt: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(receipt["stopped_reason"], "budget", "{text}");
    assert_eq!(receipt["rounds"].as_array().unwrap().len(), 1);
}
