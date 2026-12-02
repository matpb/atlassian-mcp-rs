use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::transport::testing::RecordingPacer;
use crate::transport::{Http, RetryPolicy};
use crate::upload::UploadTickets;

/// One request that reached the fake Atlassian server.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: http::HeaderMap,
    pub body: Vec<u8>,
}

impl Recorded {
    /// Parses the body as JSON; panics with the body text if it is not JSON.
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "recorded body is not JSON ({e}): {}",
                String::from_utf8_lossy(&self.body)
            )
        })
    }

    /// Decoded query parameters in order; a key without `=` gets an empty value.
    pub fn query_pairs(&self) -> Vec<(String, String)> {
        let Some(query) = self.query.as_deref() else {
            return Vec::new();
        };
        query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                (percent_decode(k), percent_decode(v))
            })
            .collect()
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                match hex {
                    Some(b) => {
                        out.push(b);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One scripted answer of the fake.
#[derive(Clone)]
pub struct Answer {
    status: u16,
    content_type: &'static str,
    headers: Vec<(String, String)>,
    body: String,
    hang: bool,
    cut: bool,
}

impl Answer {
    pub fn json(status: u16, body: Value) -> Answer {
        Answer::new(status, "application/json", body.to_string())
    }

    pub fn text(status: u16, body: &str) -> Answer {
        Answer::new(status, "text/plain; charset=utf-8", body.to_string())
    }

    /// Never answers: the request stays open until the client gives up.
    pub fn hang() -> Answer {
        let mut answer = Answer::text(200, "");
        answer.hang = true;
        answer
    }

    /// Sends the headers and part of the body, then drops the connection.
    pub fn cut_short() -> Answer {
        let mut answer = Answer::new(200, "application/json", r#"{"values":["#.to_string())
            .header("Content-Length", "4096");
        answer.cut = true;
        answer
    }

    /// Adds a response header; a `Date` set here replaces the server's own.
    pub fn header(mut self, name: &str, value: &str) -> Answer {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    fn new(status: u16, content_type: &'static str, body: String) -> Answer {
        Answer {
            status,
            content_type,
            headers: Vec::new(),
            body,
            hang: false,
            cut: false,
        }
    }
}

/// Answers for one `method path`, given in order; the last one repeats.
struct Route {
    answers: Vec<Answer>,
    served: usize,
}

#[derive(Default)]
struct Store {
    routes: HashMap<(String, String), Route>,
    requests: Vec<Recorded>,
    connections: usize,
    skips_left: usize,
    resets_left: usize,
}

type SharedStore = Arc<Mutex<Store>>;

/// In-process stand-in for Atlassian Cloud, bound to 127.0.0.1 on a random port.
#[derive(Clone)]
pub struct FakeAtlassian {
    pub base_url: String,
    store: SharedStore,
}

impl FakeAtlassian {
    pub async fn start() -> FakeAtlassian {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake Atlassian");
        let inner = listener.local_addr().expect("fake Atlassian address");
        let store: SharedStore = Arc::new(Mutex::new(Store::default()));
        let app = axum::Router::new()
            .fallback(handle)
            .with_state(store.clone());
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve fake Atlassian");
        });
        let front = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake Atlassian front door");
        let addr = front.local_addr().expect("fake Atlassian front address");
        tokio::spawn(front_door(front, inner, store.clone()));
        FakeAtlassian {
            base_url: format!("http://{addr}"),
            store,
        }
    }

    /// Answers `method path` with a JSON body. A later call for the same pair replaces it.
    pub fn on(&self, method: &str, path: &str, status: u16, body: Value) {
        self.on_sequence(method, path, vec![Answer::json(status, body)]);
    }

    /// Answers `method path` with a raw text body; use "" for an empty 204.
    pub fn on_raw(&self, method: &str, path: &str, status: u16, body: &str) {
        self.on_sequence(method, path, vec![Answer::text(status, body)]);
    }

    /// Answers `method path` with `answers` in order; the last one repeats for any further request.
    pub fn on_sequence(&self, method: &str, path: &str, answers: Vec<Answer>) {
        assert!(!answers.is_empty(), "a route needs at least one answer");
        let key = (method.to_ascii_uppercase(), path.to_string());
        let route = Route { answers, served: 0 };
        self.store().routes.insert(key, route);
    }

    /// Resets the next `count` connections as they are accepted, before any request is read.
    pub fn reset_next_connections(&self, count: usize) {
        let mut store = self.store();
        store.skips_left = 0;
        store.resets_left = count;
    }

    /// Lets `skip` connections through, then resets the next `count` as they are accepted.
    pub fn reset_connections_after(&self, skip: usize, count: usize) {
        let mut store = self.store();
        store.skips_left = skip;
        store.resets_left = count;
    }

    /// Connections accepted so far, reset ones included.
    pub fn connections(&self) -> usize {
        self.store().connections
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.store().requests.clone()
    }

    /// Returns the only recorded request; panics unless exactly one was recorded.
    pub fn only_request(&self) -> Recorded {
        let mut requests = self.requests();
        let seen: Vec<String> = requests
            .iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect();
        assert_eq!(requests.len(), 1, "expected one fake request, saw {seen:?}");
        requests.remove(0)
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().expect("fake Atlassian store lock")
    }
}

/// Accepts for the fake: resets a connection when a test asked for it, else pipes it to the real listener.
async fn front_door(front: TcpListener, inner: std::net::SocketAddr, store: SharedStore) {
    loop {
        let Ok((mut client, _)) = front.accept().await else {
            return;
        };
        let reset = {
            let mut store = store.lock().expect("fake Atlassian store lock");
            store.connections += 1;
            if store.skips_left > 0 {
                store.skips_left -= 1;
                false
            } else {
                let reset = store.resets_left > 0;
                store.resets_left = store.resets_left.saturating_sub(1);
                reset
            }
        };
        if reset {
            client.set_zero_linger().expect("zero linger");
            continue;
        }
        tokio::spawn(async move {
            if let Ok(mut server) = TcpStream::connect(inner).await {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            }
        });
    }
}

async fn handle(State(store): State<SharedStore>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(bytes) = to_bytes(body, 64 * 1024 * 1024).await else {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "fake request body over 64 MiB",
        )
            .into_response();
    };
    let method = parts.method.as_str().to_string();
    let path = parts.uri.path().to_string();
    let answer = {
        let mut store = store.lock().expect("fake Atlassian store lock");
        store.requests.push(Recorded {
            method: method.clone(),
            path: path.clone(),
            query: parts.uri.query().map(str::to_string),
            headers: parts.headers,
            body: bytes.to_vec(),
        });
        store
            .routes
            .get_mut(&(method.clone(), path.clone()))
            .map(|route| {
                let answer = route.answers[route.served.min(route.answers.len() - 1)].clone();
                route.served += 1;
                answer
            })
    };
    match answer {
        Some(answer) if answer.hang => std::future::pending().await,
        Some(answer) => respond(answer).await,
        None => {
            respond(Answer::text(
                599,
                &format!("no fake route for {method} {path}"),
            ))
            .await
        }
    }
}

async fn respond(answer: Answer) -> Response {
    let status = StatusCode::from_u16(answer.status).expect("fake route status is 100-999");
    let body = if answer.cut {
        truncated_body(&answer.body).await
    } else {
        Body::from(answer.body)
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static(answer.content_type),
    );
    for (name, value) in &answer.headers {
        response.headers_mut().insert(
            http::HeaderName::try_from(name.as_str()).expect("fake header name"),
            http::HeaderValue::try_from(value.as_str()).expect("fake header value"),
        );
    }
    response
}

/// A body that breaks off: a one-shot upstream sends `prefix` under a longer Content-Length, then closes.
async fn truncated_body(prefix: &str) -> Body {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind truncated upstream");
    let addr = listener.local_addr().expect("truncated upstream address");
    let reply =
        format!("HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n{prefix}");
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept truncated upstream");
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(
                socket
                    .read_u8()
                    .await
                    .expect("read truncated upstream request"),
            );
        }
        socket
            .write_all(reply.as_bytes())
            .await
            .expect("write truncated upstream reply");
    });
    let upstream = reqwest::Client::new()
        .get(format!("http://{addr}/"))
        .send()
        .await
        .expect("truncated upstream reply");
    Body::new(reqwest::Body::from(upstream))
}

/// The real MCP app, with outgoing Atlassian calls pointed at `fake`.
pub struct Mcp {
    pub base_url: String,
    pub fake: FakeAtlassian,
    client: reqwest::Client,
    pacer: Arc<RecordingPacer>,
}

const MAX_UPLOAD: usize = 1024 * 1024;

impl Mcp {
    pub async fn start() -> Mcp {
        Mcp::start_with_max_upload(MAX_UPLOAD).await
    }

    pub async fn start_with_max_upload(bytes: usize) -> Mcp {
        Mcp::launch(
            RetryPolicy::default(),
            RecordingPacer::new(0.0),
            None,
            bytes,
        )
        .await
    }

    /// Starts with a chosen retry policy and pacer; waits are recorded, never slept.
    pub async fn start_with_retry(policy: RetryPolicy, pacer: RecordingPacer) -> Mcp {
        Mcp::launch(policy, pacer, None, MAX_UPLOAD).await
    }

    /// Starts with `timeout` as the upstream request timeout instead of the production one.
    pub async fn start_with_timeout(timeout: Duration) -> Mcp {
        let pacer = RecordingPacer::new(0.0);
        Mcp::launch(RetryPolicy::default(), pacer, Some(timeout), MAX_UPLOAD).await
    }

    async fn launch(
        policy: RetryPolicy,
        pacer: RecordingPacer,
        timeout: Option<Duration>,
        max_upload: usize,
    ) -> Mcp {
        let fake = FakeAtlassian::start().await;
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind MCP server");
        let base_url = format!("http://{}", listener.local_addr().expect("MCP address"));
        let pacer = Arc::new(pacer);
        let http = match timeout {
            Some(timeout) => Http::with_timeout(policy, pacer.clone(), timeout),
            None => Http::with_pacer(policy, pacer.clone()),
        }
        .expect("build HTTP client");
        let app = crate::build_app(
            http,
            UploadTickets::default(),
            Some(base_url.clone()),
            max_upload,
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve MCP");
        });
        Mcp {
            base_url,
            fake,
            client: reqwest::Client::new(),
            pacer,
        }
    }

    /// Every wait the retry path asked for, in order.
    pub fn sleeps(&self) -> Vec<Duration> {
        self.pacer.sleeps()
    }

    /// Sends a JSON-RPC request with all credential headers pointing at the fake.
    pub async fn rpc(&self, method: &str, params: Value) -> Value {
        self.post_rpc(method, params, true).await
    }

    /// Sends a JSON-RPC request with no credential headers.
    pub async fn rpc_without_creds(&self, method: &str, params: Value) -> Value {
        self.post_rpc(method, params, false).await
    }

    /// Calls a tool and returns the parsed JSON of its text content; panics on error.
    pub async fn call(&self, tool: &str, args: Value) -> Value {
        let text = self.call_text(tool, args).await;
        serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("tool {tool} output is not JSON ({e}): {text}"))
    }

    /// Calls a tool and returns its raw text content; panics on a JSON-RPC or tool error.
    pub async fn call_text(&self, tool: &str, args: Value) -> String {
        let resp = self.call_raw(tool, args).await;
        if resp.get("error").is_some() || resp["result"]["isError"] == true {
            panic!("tool {tool} failed: {resp:#}");
        }
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("tool {tool} returned no text content: {resp:#}"))
            .to_string()
    }

    /// Calls a tool expecting failure; returns the JSON-RPC error object or the isError result.
    pub async fn call_err(&self, tool: &str, args: Value) -> Value {
        let resp = self.call_raw(tool, args).await;
        if let Some(err) = resp.get("error") {
            return err.clone();
        }
        if resp["result"]["isError"] == true {
            return resp["result"].clone();
        }
        panic!("tool {tool} succeeded but an error was expected: {resp:#}");
    }

    /// Calls a tool and returns the whole JSON-RPC response, error or not.
    pub async fn call_raw(&self, tool: &str, args: Value) -> Value {
        self.rpc("tools/call", json!({"name": tool, "arguments": args}))
            .await
    }

    async fn post_rpc(&self, method: &str, params: Value, with_creds: bool) -> Value {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let mut req = self
            .client
            .post(format!("{}/mcp", self.base_url))
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(&body);
        if with_creds {
            let fake = &self.fake.base_url;
            req = req
                .header("X-Atlassian-Site-Url", fake)
                .header("X-Atlassian-Email", "tester@example.com")
                .header("X-Atlassian-Api-Token", "test-token")
                .header("X-Bitbucket-Workspace", "ws")
                .header("X-Bitbucket-Username", "tester@example.com")
                .header("X-Bitbucket-Api-Token", "bb-token")
                .header("X-Bitbucket-Base-Url", format!("{fake}/2.0"));
        }
        let response = req.send().await.expect("send MCP request");
        let status = response.status();
        let text = response.text().await.expect("read MCP response");
        serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("MCP response is not JSON (HTTP {status}, {e}): {text}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorded_with_query(query: Option<&str>) -> Recorded {
        Recorded {
            method: "GET".into(),
            path: "/x".into(),
            query: query.map(str::to_string),
            headers: http::HeaderMap::new(),
            body: Vec::new(),
        }
    }

    #[test]
    fn query_pairs_decode_percent_and_plus() {
        let r = recorded_with_query(Some("a=b%20c&x=1+2&flag&q=%2F%zz"));
        assert_eq!(
            r.query_pairs(),
            vec![
                ("a".to_string(), "b c".to_string()),
                ("x".to_string(), "1 2".to_string()),
                ("flag".to_string(), String::new()),
                ("q".to_string(), "/%zz".to_string()),
            ]
        );
    }

    #[test]
    fn query_pairs_empty_without_query() {
        assert!(recorded_with_query(None).query_pairs().is_empty());
    }

    #[test]
    fn recorded_json_parses_body() {
        let mut r = recorded_with_query(None);
        r.body = br#"{"a":[1,"x"]}"#.to_vec();
        assert_eq!(r.json(), json!({"a": [1, "x"]}));
    }

    #[tokio::test]
    async fn later_route_replaces_earlier_and_unmatched_is_599() {
        let fake = FakeAtlassian::start().await;
        fake.on("get", "/a", 200, json!({"v": 1}));
        fake.on("GET", "/a", 201, json!({"v": 2}));
        let client = reqwest::Client::new();

        let hit = client
            .get(format!("{}/a?ignored=1", fake.base_url))
            .send()
            .await
            .expect("GET /a");
        assert_eq!(hit.status().as_u16(), 201);
        assert_eq!(hit.text().await.expect("body"), r#"{"v":2}"#);

        let miss = client
            .delete(format!("{}/nope", fake.base_url))
            .send()
            .await
            .expect("DELETE /nope");
        assert_eq!(miss.status().as_u16(), 599);
        assert_eq!(
            miss.text().await.expect("body"),
            "no fake route for DELETE /nope"
        );

        let seen: Vec<(String, String)> = fake
            .requests()
            .into_iter()
            .map(|r| (r.method, r.path))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("GET".to_string(), "/a".to_string()),
                ("DELETE".to_string(), "/nope".to_string()),
            ]
        );
    }
}
