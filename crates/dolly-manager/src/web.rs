//! The web console: serves its files and passes requests on.
//!
//! It has no abilities of its own. A request is one of the operations in the
//! table, made by an operator whose rights come from the session. What is
//! special here is only who may ask:
//!
//! * The console is off unless `manager.json` switches it on, and can only be
//!   reached from this machine.
//! * A session begins with a code that can be used once. Only somebody who can
//!   use the manager's socket gets one.
//! * Every request needs two secrets. The cookie cannot be read by scripts.
//!   The token is kept by the page. Browsers send cookies to all ports of a
//!   machine, so a module that listens on another port may see the cookie. The
//!   token stays with the page's own origin.
//! * Host, origin and type of each request are checked, so that other sites
//!   cannot use the browser of somebody who has a session.

use crate::operations::{Operator, Right, find};
use crate::registry::uptime_ms;
use crate::settings;
use crate::{Answer, Manager};
use dolly_host::control::{Refusal, refuse};
use dolly_host::{HostError, Result, new_id};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

const INVITATION_MS: u64 = 5 * 60 * 1000;
const MAX_INVITATIONS: usize = 16;
const MAX_SESSIONS: usize = 32;
const MAX_CONNECTIONS: usize = 64;
/// Room for a template and a deployment file.
const MAX_BODY: usize = 1 << 20;
const TOKEN: &str = "x-dolly-token";

/// The files of the console, which are part of this program.
const FILES: &[(&str, &str, &str)] = &[
    ("/", "text/html; charset=utf-8", include_str!("../web/index.html")),
    ("/style.css", "text/css; charset=utf-8", include_str!("../web/style.css")),
    ("/main.js", "text/javascript; charset=utf-8", include_str!("../web/main.js")),
    ("/page.js", "text/javascript; charset=utf-8", include_str!("../web/page.js")),
    ("/instance.js", "text/javascript; charset=utf-8", include_str!("../web/instance.js")),
    ("/editor.js", "text/javascript; charset=utf-8", include_str!("../web/editor.js")),
    ("/graph.js", "text/javascript; charset=utf-8", include_str!("../web/graph.js")),
    ("/draft.js", "text/javascript; charset=utf-8", include_str!("../web/draft.js")),
    ("/chart.js", "text/javascript; charset=utf-8", include_str!("../web/chart.js")),
    ("/text.js", "text/javascript; charset=utf-8", include_str!("../web/text.js")),
];

/// Only the files above and requests to this address. No inline scripts, no
/// text that is turned into elements, and no page around this one.
const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
    connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; \
    frame-ancestors 'none'; require-trusted-types-for 'script'";

type Secret = [u8; 32];

/// Secrets are compared by their digest. How long that takes says nothing
/// about them.
fn digest(secret: &str) -> Secret {
    Sha256::digest(secret.as_bytes()).into()
}

struct Invitation {
    code: Secret,
    right: Right,
    /// In milliseconds since the machine was started.
    until: u64,
}

struct Session {
    id: String,
    cookie: Secret,
    token: Secret,
    right: Right,
    until: u64,
    /// Seconds since 1970.
    since: u64,
}

#[derive(Default)]
struct Doors {
    invitations: Vec<Invitation>,
    sessions: Vec<Session>,
}

pub struct Web {
    listener: Mutex<Option<TcpListener>>,
    address: SocketAddr,
    session_ms: u64,
    doors: Mutex<Doors>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

impl Web {
    pub async fn open(settings: &settings::Web) -> Result<Web> {
        let cannot =
            |e| HostError(format!("the web console cannot listen at {}: {e}", settings.listen));
        let listener = TcpListener::bind(settings.listen).await.map_err(cannot)?;
        let address = listener.local_addr().map_err(cannot)?;
        Ok(Web {
            listener: Mutex::new(Some(listener)),
            address,
            session_ms: settings.session_hours * 3_600_000,
            doors: Mutex::default(),
        })
    }

    fn doors(&self) -> std::sync::MutexGuard<'_, Doors> {
        let mut doors = self.doors.lock().expect("no panic while held");
        let now = uptime_ms();
        doors.invitations.retain(|i| i.until > now);
        doors.sessions.retain(|s| s.until > now);
        doors
    }

    /// An address that opens one session with this right.
    pub fn invite(&self, right: Right) -> Answer {
        let code = new_id("");
        let mut doors = self.doors();
        if doors.invitations.len() == MAX_INVITATIONS {
            doors.invitations.remove(0);
        }
        let until = uptime_ms() + INVITATION_MS;
        doors.invitations.push(Invitation { code: digest(&code), right, until });
        Ok(json!({
            // Browsers do not send what follows the # to anybody.
            "url": format!("http://{}/#code={code}", self.address),
            "right": right, "expiresInSeconds": INVITATION_MS / 1000,
        }))
    }

    pub fn sessions(&self) -> Vec<Value> {
        let (now, clock) = (now(), uptime_ms());
        let doors = self.doors();
        let one = |s: &Session| {
            json!({"session": s.id, "right": s.right, "since": s.since,
                   "expiresAt": now + (s.until - clock) / 1000})
        };
        doors.sessions.iter().map(one).collect()
    }

    /// Ends one session, or all if `id` is empty. Returns how many.
    pub fn close(&self, id: &str) -> usize {
        let mut doors = self.doors();
        let before = doors.sessions.len();
        doors.sessions.retain(|s| !id.is_empty() && s.id != id);
        if id.is_empty() {
            doors.invitations.clear();
        }
        before - doors.sessions.len()
    }

    /// Uses up an invitation. Returns the answer and the cookie.
    fn enter(&self, code: &str) -> Option<(Value, String)> {
        let mut doors = self.doors();
        let wanted = digest(code);
        let index = doors.invitations.iter().position(|i| i.code == wanted)?;
        let right = doors.invitations.remove(index).right;
        if doors.sessions.len() == MAX_SESSIONS {
            doors.sessions.remove(0);
        }
        let (cookie, token) = (new_id(""), new_id(""));
        let id = new_id("")[..8].to_string();
        let answer = json!({
            "token": token, "right": right, "session": id,
            "expiresAt": now() + self.session_ms / 1000,
        });
        doors.sessions.push(Session {
            id,
            cookie: digest(&cookie),
            token: digest(&token),
            right,
            until: uptime_ms() + self.session_ms,
            since: now(),
        });
        Some((answer, cookie))
    }

    fn cookie_name(&self) -> String {
        format!("dolly-{}", self.address.port())
    }

    /// The operator behind a request, if both secrets belong to one session.
    fn operator(&self, headers: &HeaderMap) -> Option<Operator> {
        let name = self.cookie_name();
        let cookies = headers.get(header::COOKIE)?.to_str().ok()?;
        let cookie = cookies
            .split(';')
            .filter_map(|c| c.trim().split_once('='))
            .find(|(n, _)| *n == name)?;
        let (cookie, token) = (digest(cookie.1), digest(headers.get(TOKEN)?.to_str().ok()?));
        let doors = self.doors();
        let session = doors.sessions.iter().find(|s| s.cookie == cookie && s.token == token)?;
        Some(Operator { name: format!("web {}", session.id), right: session.right })
    }

    /// Whether the browser means this very server. Another name that leads
    /// here belongs to a site that wants to be taken for it.
    fn is_host(&self, headers: &HeaderMap) -> bool {
        let port = self.address.port();
        let names = match self.address.ip() {
            IpAddr::V4(ip) => [ip.to_string(), "localhost".into()],
            IpAddr::V6(ip) => [format!("[{ip}]"), "localhost".into()],
        };
        let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or_default();
        names.iter().any(|n| host == format!("{n}:{port}") || (port == 80 && host == n))
    }
}

/// Whether a page of this server made the request.
fn is_own_page(headers: &HeaderMap) -> bool {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let host = text("host").unwrap_or_default();
    text("origin").is_some_and(|o| o.strip_prefix("http://") == Some(host))
        && text("sec-fetch-site").is_none_or(|s| s == "same-origin")
        && text("content-type") == Some("application/json")
}

type Page = Response<Full<Bytes>>;

fn page(status: StatusCode, kind: &'static str, body: impl Into<Bytes>) -> Page {
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    for (name, value) in [
        ("content-type", kind),
        ("content-security-policy", POLICY),
        ("cache-control", "no-store"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

fn data(status: StatusCode, value: &Value) -> Page {
    page(status, "application/json", value.to_string())
}

fn refused(status: StatusCode, code: &str, message: &str) -> Page {
    data(status, &json!({"error": {"code": code, "message": message}}))
}

fn status_of(refusal: &Refusal) -> StatusCode {
    match refusal.code {
        "BAD_FIELDS" | "UNSUPPORTED" => StatusCode::BAD_REQUEST,
        "FORBIDDEN" => StatusCode::FORBIDDEN,
        "NOT_FOUND" => StatusCode::NOT_FOUND,
        "FAILED" | "UNKNOWN" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::CONFLICT,
    }
}

/// Serves the console until the task is aborted, or nothing if it is off.
pub async fn serve(manager: Arc<Manager>) {
    let Ok(web) = &manager.web else { return };
    let listener = web.listener.lock().expect("no panic while held").take();
    let Some(listener) = listener else { return };
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let slot = slots.clone().acquire_owned().await.expect("never closed");
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let manager = manager.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let service = service_fn(|request| {
                let manager = manager.clone();
                async move { Ok::<_, Infallible>(respond(manager, request).await) }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(60))
                .max_buf_size(32 * 1024)
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

async fn respond(manager: Arc<Manager>, request: Request<Incoming>) -> Page {
    let web = manager.web.as_ref().expect("served only if on");
    if !web.is_host(request.headers()) {
        let text = "this address belongs to another site";
        return refused(StatusCode::MISDIRECTED_REQUEST, "WRONG_HOST", text);
    }
    let path = request.uri().path().to_string();
    if *request.method() == Method::GET {
        return match FILES.iter().find(|(name, _, _)| *name == path) {
            Some((_, kind, contents)) => page(StatusCode::OK, kind, *contents),
            None => refused(StatusCode::NOT_FOUND, "NOT_FOUND", "there is no such page"),
        };
    }
    if *request.method() != Method::POST {
        return refused(StatusCode::METHOD_NOT_ALLOWED, "UNSUPPORTED", "use GET or POST");
    }
    if !is_own_page(request.headers()) {
        let text = "the request does not come from the console";
        return refused(StatusCode::FORBIDDEN, "WRONG_ORIGIN", text);
    }
    // Before the body is read: strangers cannot make this program work.
    let operator = web.operator(request.headers());
    if operator.is_none() && path != "/login" {
        let text = "there is no session, or it has ended";
        return refused(StatusCode::UNAUTHORIZED, "NO_SESSION", text);
    }
    let headers = request.headers().clone();
    let limit = if operator.is_some() { MAX_BODY } else { 1024 };
    let body = Limited::new(request.into_body(), limit).collect();
    let body = match tokio::time::timeout(Duration::from_secs(20), body).await {
        Ok(Ok(body)) => body.to_bytes(),
        _ => {
            return refused(
                StatusCode::BAD_REQUEST,
                "BAD_FIELDS",
                "the request is too long or slow",
            );
        }
    };
    let Ok(p) = dolly_config::parse::<Value>(&body) else {
        return refused(StatusCode::BAD_REQUEST, "BAD_FIELDS", "the request is not strict JSON");
    };
    match (path.as_str(), operator) {
        ("/login", _) => log_in(web, &p),
        ("/logout", Some(operator)) => {
            web.close(operator.name.trim_start_matches("web "));
            data(StatusCode::OK, &json!({"ok": {}}))
        }
        (path, Some(operator)) => {
            let Some(name) = path.strip_prefix("/api/").map(String::from) else {
                return refused(StatusCode::NOT_FOUND, "NOT_FOUND", "there is no such address");
            };
            let answer = carry_out(&manager, operator, name, p).await;
            if web.operator(&headers).is_none() {
                let text = "the session was ended in the meantime";
                return refused(StatusCode::UNAUTHORIZED, "NO_SESSION", text);
            }
            match answer {
                Ok(value) => data(StatusCode::OK, &json!({"ok": value})),
                Err(r) => refused(status_of(&r), r.code, &r.message),
            }
        }
        (_, None) => unreachable!("refused above"),
    }
}

fn log_in(web: &Web, p: &Value) -> Page {
    let Some((answer, cookie)) = web.enter(p["code"].as_str().unwrap_or_default()) else {
        let text = "the code is unknown, was used already or is too old";
        return refused(StatusCode::UNAUTHORIZED, "NO_SESSION", text);
    };
    let mut response = data(StatusCode::OK, &json!({"ok": answer}));
    let cookie = format!(
        "{}={cookie}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}",
        web.cookie_name(),
        web.session_ms / 1000
    );
    let cookie = HeaderValue::from_str(&cookie).expect("letters, digits and signs");
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    response
}

async fn carry_out(manager: &Arc<Manager>, operator: Operator, name: String, p: Value) -> Answer {
    if find(&name).is_some_and(|o| o.is_change) {
        // Goes on if the page is closed in the meantime.
        let manager = manager.clone();
        let done = tokio::spawn(async move { manager.handle(&operator, &name, p).await });
        return done.await.unwrap_or_else(|_| refuse("FAILED", "the manager has a mistake"));
    }
    manager.handle(&operator, &name, p).await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn web() -> Web {
        let settings = settings::Web { listen: "127.0.0.1:0".parse().unwrap(), session_hours: 1 };
        Web::open(&settings).await.unwrap()
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs.iter().map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap())).collect()
    }

    fn code(web: &Web, right: Right) -> String {
        let url = web.invite(right).unwrap()["url"].as_str().unwrap().to_string();
        url.split_once("#code=").unwrap().1.to_string()
    }

    #[tokio::test]
    async fn a_session_needs_both_secrets_and_a_code_works_once() {
        let web = web().await;
        let code = code(&web, Right::Look);
        assert!(web.enter("").is_none() && web.enter(&code[1..]).is_none());
        let (answer, cookie) = web.enter(&code).unwrap();
        assert!(web.enter(&code).is_none(), "used up");
        let name = web.cookie_name();
        let cookie = format!("other=1; {name}={cookie}");
        let token = answer["token"].as_str().unwrap();
        let both = headers(&[("cookie", &cookie), (TOKEN, token)]);
        let operator = web.operator(&both).unwrap();
        assert_eq!(operator.right, Right::Look);
        assert!(web.operator(&headers(&[("cookie", &cookie)])).is_none());
        assert!(web.operator(&headers(&[(TOKEN, token)])).is_none());
        assert!(web.operator(&headers(&[("cookie", &cookie), (TOKEN, "x")])).is_none());
        // The secrets of two sessions do not add up to one.
        let (other, _) = web.enter(&self::code(&web, Right::Operate)).unwrap();
        let mixed = headers(&[("cookie", &cookie), (TOKEN, other["token"].as_str().unwrap())]);
        assert!(web.operator(&mixed).is_none());
        assert_eq!(web.sessions().len(), 2);
        assert_eq!(web.close(answer["session"].as_str().unwrap()), 1);
        assert!(web.operator(&both).is_none());
        assert_eq!(web.close(""), 1);
    }

    #[tokio::test]
    async fn sessions_and_codes_end() {
        let web = web().await;
        let late = code(&web, Right::Operate);
        web.doors.lock().unwrap().invitations[0].until = uptime_ms();
        assert!(web.enter(&late).is_none());
        let (answer, cookie) = web.enter(&code(&web, Right::Operate)).unwrap();
        let cookie = format!("{}={cookie}", web.cookie_name());
        let both = headers(&[("cookie", &cookie), (TOKEN, answer["token"].as_str().unwrap())]);
        assert!(web.operator(&both).is_some());
        web.doors.lock().unwrap().sessions[0].until = uptime_ms();
        assert!(web.operator(&both).is_none());
        for _ in 0..MAX_SESSIONS + 3 {
            web.enter(&code(&web, Right::Look)).unwrap();
        }
        assert_eq!(web.sessions().len(), MAX_SESSIONS);
    }

    #[tokio::test]
    async fn other_names_and_pages_are_recognized() {
        let web = web().await;
        let port = web.address.port();
        let is_host = |host: String| web.is_host(&headers(&[("host", &host)]));
        assert!(is_host(format!("127.0.0.1:{port}")) && is_host(format!("localhost:{port}")));
        for host in ["evil.example".to_string(), format!("evil.example:{port}"), "127.0.0.1".into()]
        {
            assert!(!is_host(host));
        }
        assert!(!web.is_host(&HeaderMap::new()));

        let own = [
            ("host", "127.0.0.1:1"),
            ("origin", "http://127.0.0.1:1"),
            ("content-type", "application/json"),
        ];
        assert!(is_own_page(&headers(&own)));
        for (name, value) in [
            ("origin", "http://127.0.0.1:2"),
            ("origin", "https://127.0.0.1:1"),
            ("origin", "null"),
            ("sec-fetch-site", "same-site"),
            ("sec-fetch-site", "cross-site"),
            ("content-type", "text/plain"),
        ] {
            let mut changed = headers(&own);
            changed.insert(name, value.parse().unwrap());
            assert!(!is_own_page(&changed), "{name}: {value}");
        }
        let mut without = headers(&own);
        without.remove("origin");
        assert!(!is_own_page(&without));
    }
}
