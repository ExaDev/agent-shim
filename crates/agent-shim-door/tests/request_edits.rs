//! The bytes an HTTP provider is sent when the door edits a Messages request for it, and the answers a client gets when it does not.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use agent_shim_door::route::{
    FrontDoorRoute, MESSAGES_BODY_LIMIT_BYTES, ModelChoice, RoutedRequest, RoutedResponse,
    SessionIdentity,
};
use agent_shim_door::splice::{
    DroppedLogCache, HELD_ANSWER_LIMIT_BYTES, HttpRequestEditDeps, MAX_LOGGED_TOOLS,
    ServedModelResolution, ServedModels, editing_http_request,
};
use agent_shim_net::http_client::{BoxBody, channel_body, full_body};
use bytes::Bytes;
use http::{HeaderMap, Method};
use http_body_util::BodyExt as _;
use tokio::sync::{mpsc, watch};

const CLIENT: &str = r#"{"name":"edit","input_schema":{"type":"object"}}"#;
const SERVER: &str = r#"{"type":"web_search_20250305","name":"web_search"}"#;
const LIMIT: usize = 64 * 1024;
const MISSING: &str = r#"{"error":{"message":"The model `served` does not exist"}}"#;

/// What the provider answers each request in turn; one it has no answer for gets a 200.
#[derive(Clone)]
struct Answer {
    status: u16,
    headers: Vec<(&'static str, &'static str)>,
    writes: Vec<Bytes>,
}

impl Answer {
    fn new(status: u16, text: &str) -> Self {
        Self {
            status,
            headers: Vec::new(),
            writes: vec![Bytes::copy_from_slice(text.as_bytes())],
        }
    }
}

#[derive(Default)]
struct Provider {
    answers: Mutex<Vec<Answer>>,
    bodies: Mutex<Vec<Bytes>>,
    headers: Mutex<Vec<HeaderMap>>,
    choice: Mutex<Option<ModelChoice>>,
}

impl FrontDoorRoute for Provider {
    fn name(&self) -> &str {
        "local"
    }
    fn headroom_eligible(&self) -> bool {
        false
    }
    fn headroom_upstream(&self) -> Option<&str> {
        None
    }
    fn serve<'a>(
        &'a self,
        request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            self.headers.lock().unwrap().push(request.headers);
            let sent = request.body.collect().await.unwrap().to_bytes();
            self.bodies.lock().unwrap().push(sent);
            if let Some(choice) = self.choice.lock().unwrap().take() {
                response.note_model_choice(choice);
            }
            let answer = {
                let mut answers = self.answers.lock().unwrap();
                if answers.is_empty() {
                    Answer::new(200, "ok")
                } else {
                    answers.remove(0)
                }
            };
            let headers = answer.headers.iter();
            let headers = headers.map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
            response.start(answer.status, headers.collect());
            response.flush();
            for piece in answer.writes {
                response.write(piece).await;
            }
            response.end().await;
        })
    }
}

/// What the client sees, in the order it sees it.
#[derive(Default)]
struct Client {
    events: Mutex<Vec<&'static str>>,
    status: Mutex<Option<u16>>,
    body: Mutex<Vec<u8>>,
    choice: Mutex<Option<ModelChoice>>,
}

impl Client {
    fn saw(&self, event: &'static str) {
        let mut events = self.events.lock().unwrap();
        if events.last() != Some(&event) {
            events.push(event);
        }
    }
}

impl RoutedResponse for Client {
    fn headers_sent(&self) -> bool {
        self.status.lock().unwrap().is_some()
    }
    fn start(&self, status: u16, _: BTreeMap<String, String>) {
        self.saw("head");
        *self.status.lock().unwrap() = Some(status);
    }
    fn flush(&self) {
        self.saw("flush");
    }
    fn write(&self, chunk: Bytes) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.saw("body");
        self.body.lock().unwrap().extend_from_slice(&chunk);
        Box::pin(async {})
    }
    fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.saw("end");
        Box::pin(async {})
    }
    fn destroy(&self) {
        self.saw("destroyed");
    }
    fn note_model_choice(&self, choice: ModelChoice) {
        *self.choice.lock().unwrap() = Some(choice);
    }
}

/// Names the first model until asked to read the list again, and the second after.
struct List(Result<[&'static str; 2], u16>, Mutex<Vec<bool>>);

impl ServedModels for List {
    fn resolve(
        &self,
        refresh: bool,
    ) -> Pin<Box<dyn Future<Output = ServedModelResolution> + Send + '_>> {
        self.1.lock().unwrap().push(refresh);
        let resolved = match self.0 {
            Ok(models) => ServedModelResolution::Ok {
                model: models[usize::from(refresh)].to_owned(),
            },
            Err(status) => ServedModelResolution::Failed {
                status,
                message: "the list cannot be read".to_owned(),
            },
        };
        Box::pin(async { resolved })
    }
}

/// A provider the door edits requests for.
struct Door {
    provider: Arc<Provider>,
    list: Arc<List>,
    drop_tools: bool,
    text_references: bool,
    logged: Arc<Mutex<DroppedLogCache>>,
    logs: Arc<Mutex<Vec<String>>>,
    told: Arc<Mutex<Vec<String>>>,
}

struct Sent {
    client: Arc<Client>,
    bodies: Vec<Bytes>,
}

impl Sent {
    fn status(&self) -> Option<u16> {
        *self.client.status.lock().unwrap()
    }
    fn answer(&self) -> String {
        String::from_utf8(self.client.body.lock().unwrap().clone()).unwrap()
    }
    fn assert_refused(&self, status: u16, naming: &str) {
        assert_eq!(self.status(), Some(status), "{}", self.answer());
        assert!(self.answer().contains(naming), "{}", self.answer());
        assert!(self.bodies.is_empty(), "the provider was sent the request");
    }
}

impl Door {
    fn new(drop_tools: bool, text_references: bool) -> Self {
        Self {
            provider: Arc::default(),
            list: Arc::new(List(Ok(["served", "later"]), Mutex::default())),
            drop_tools,
            text_references,
            logged: Arc::default(),
            logs: Arc::default(),
            told: Arc::default(),
        }
    }

    /// Answers the requests that reach the provider with `answers`, in order.
    fn answering(self, answers: Vec<Answer>) -> Self {
        *self.provider.answers.lock().unwrap() = answers;
        self
    }

    fn listing(mut self, models: Result<[&'static str; 2], u16>) -> Self {
        self.list = Arc::new(List(models, Mutex::default()));
        self
    }

    fn route(&self, provider: &str) -> Arc<dyn FrontDoorRoute> {
        let (logs, told) = (Arc::clone(&self.logs), Arc::clone(&self.told));
        editing_http_request(
            Arc::clone(&self.provider) as Arc<dyn FrontDoorRoute>,
            HttpRequestEditDeps {
                provider: provider.to_owned(),
                server_tools_drop: self.drop_tools,
                tool_references_text: self.text_references,
                served: Some(Arc::clone(&self.list) as Arc<dyn ServedModels>),
                dropped_logged: Arc::clone(&self.logged),
                dropped_logged_limit: 2,
                log: Arc::new(move |line| logs.lock().unwrap().push(line.to_owned())),
                served_model_sent: Some(Arc::new(move |model| {
                    told.lock().unwrap().push(model.to_owned());
                })),
                body_limit_bytes: LIMIT,
            },
        )
    }

    async fn send(&self, body: impl AsRef<[u8]>) -> Sent {
        let body = full_body(Bytes::copy_from_slice(body.as_ref()));
        self.send_as("local", "session", &[], body).await
    }

    async fn send_as(
        &self,
        provider: &str,
        session: &str,
        headers: &[(&'static str, &str)],
        body: BoxBody,
    ) -> Sent {
        let (_gone, abort) = watch::channel(false);
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.insert(*name, value.parse().unwrap());
        }
        let request = RoutedRequest {
            method: Method::POST,
            url: "/v1/messages?beta=true".to_owned(),
            headers: map,
            body,
            abort,
            session: SessionIdentity {
                session_id: Some(session.to_owned()),
                ..SessionIdentity::default()
            },
            door_scoped: false,
        };
        let client = Arc::new(Client::default());
        let answered = Arc::clone(&client) as Arc<dyn RoutedResponse>;
        self.route(provider).serve(request, answered).await;
        Sent {
            client,
            bodies: self.provider.bodies.lock().unwrap().clone(),
        }
    }

    fn logs(&self) -> Vec<String> {
        self.logs.lock().unwrap().clone()
    }
}

fn dropping() -> Door {
    Door::new(true, false)
}

fn forwarding() -> Door {
    Door::new(false, false)
}

async fn assert_sent(door: Door, body: &[u8], expected: &[u8]) {
    let sent = door.send(body).await;
    assert_eq!(sent.status(), Some(200), "{}", sent.answer());
    let text = String::from_utf8_lossy;
    assert_eq!(sent.bodies.len(), 1);
    assert_eq!(text(&sent.bodies[0]), text(expected));
    assert_eq!(sent.bodies[0], expected);
}

// The bytes of an edited body.

#[tokio::test]
async fn dropping_server_tools_removes_their_spans_and_no_other_byte() {
    for (body, expected) in [
        (
            format!(
                "{{ \"big\":12345678901234567890,\"f\":1.0, \"tools\" : [ {CLIENT} , {SERVER} ] ,\"tail\":1e400}}"
            ),
            format!(
                "{{ \"big\":12345678901234567890,\"f\":1.0, \"tools\" : [ {CLIENT}  ] ,\"tail\":1e400}}"
            ),
        ),
        (
            format!(r#"{{"model":"m","tools":[{SERVER},{CLIENT},{SERVER},{CLIENT},{SERVER}]}}"#),
            format!(r#"{{"model":"m","tools":[{CLIENT},{CLIENT}]}}"#),
        ),
        (
            format!(
                r#"{{"model":"m","tools":[{SERVER}],"tool_choice":{{"type":"auto"}},"max_tokens":5}}"#
            ),
            r#"{"model":"m","max_tokens":5}"#.to_owned(),
        ),
        (
            format!(r#"{{"tools":[{SERVER}],"tool_choice":{{"type":"auto"}},"model":"m"}}"#),
            r#"{"model":"m"}"#.to_owned(),
        ),
        (
            format!(r#"{{"model":"m","tools":[{SERVER}],"tool_choice":{{"type":"auto"}}}}"#),
            r#"{"model":"m"}"#.to_owned(),
        ),
        (format!(r#"{{"tools":[{SERVER}]}}"#), "{}".to_owned()),
        (
            format!(
                r#"{{"tools":[{CLIENT},{SERVER}],"tool_choice":{{"type":"tool","name":"web_search"}},"model":"m"}}"#
            ),
            format!(r#"{{"tools":[{CLIENT}],"model":"m"}}"#),
        ),
        (
            format!(
                r#"{{"tools":[{CLIENT},{SERVER}],"tool_choice":{{"type":"tool","name":"edit"}},"model":"m"}}"#
            ),
            format!(
                r#"{{"tools":[{CLIENT}],"tool_choice":{{"type":"tool","name":"edit"}},"model":"m"}}"#
            ),
        ),
    ] {
        assert_sent(dropping(), body.as_bytes(), expected.as_bytes()).await;
    }
}

#[tokio::test]
async fn a_body_with_nothing_to_edit_is_sent_as_it_came() {
    let numbers = format!(
        r#"{{"model":"m","tools":[{CLIENT}],"messages":[{{"input":{{"big":12345678901234567890,"f":1.0,"e":1e400}}}}]}}"#
    );
    let not_utf8 = [
        b"{\"model\":\"m\",\"note\":\"".as_slice(),
        &[0xff, 0xfe, 0x80],
        b"\",\"tools\":[]}",
    ]
    .concat();
    for body in [
        numbers.as_bytes(),
        &not_utf8,
        b"",
        b"[]",
        b"not json",
        br#"{"max_tokens":5}"#,
        br#"{"model":"x","pad":1,"model":"auto"}"#,
        br#"{"model":"x","model":"y"}"#,
        br#"{"model":"m",garbage,"tools":[]}"#,
        "\u{feff}{\"model\":\"claude-sonnet-5-5\"}".as_bytes(),
    ] {
        assert_sent(dropping(), body, body).await;
        assert_sent(forwarding(), body, body).await;
    }
}

#[tokio::test]
async fn a_body_no_parser_reads_is_never_edited_into_one_that_is_read() {
    for choice in [
        r#""tool_choice":01"#,
        r#""tool_choice":{"type":"auto",}"#,
        r#""tool_choice":[ull]"#,
    ] {
        let body = format!(r#"{{"model":"m","tools":[{SERVER}],{choice}}}"#);
        assert_sent(dropping(), body.as_bytes(), body.as_bytes()).await;
    }
}

#[tokio::test]
async fn the_model_auto_becomes_the_one_served_at_its_own_bytes() {
    for (body, expected) in [
        (
            format!(r#"{{"model":"auto","tools":[{SERVER}]}}"#),
            r#"{"model":"served"}"#.to_owned(),
        ),
        (
            format!(r#"{{"tools":[{SERVER}],"model":"auto"}}"#),
            r#"{"model":"served"}"#.to_owned(),
        ),
        (
            format!(r#"{{"a":1,"model":"auto","tools":[{SERVER}]}}"#),
            r#"{"a":1,"model":"served"}"#.to_owned(),
        ),
        (
            format!(r#"{{"tools":[{CLIENT},{SERVER}],"model":"auto"}}"#),
            format!(r#"{{"tools":[{CLIENT}],"model":"served"}}"#),
        ),
        (
            format!("{{\"note\":\"café 日本 \u{1f600}\",\"model\":\"auto\",\"tools\":[{SERVER}]}}"),
            "{\"note\":\"café 日本 \u{1f600}\",\"model\":\"served\"}".to_owned(),
        ),
    ] {
        assert_sent(dropping(), body.as_bytes(), expected.as_bytes()).await;
    }
    for door in [dropping, forwarding] {
        for (body, expected) in [
            (r#"{"model":"auto","n":1}"#, r#"{"model":"served","n":1}"#),
            // The name is the decoded value.
            (r#"{"model":"\u0061uto"}"#, r#"{"model":"served"}"#),
            (
                "\u{feff}{\"model\":\"auto\"}",
                "\u{feff}{\"model\":\"served\"}",
            ),
        ] {
            assert_sent(door(), body.as_bytes(), expected.as_bytes()).await;
        }
    }
    let tools = format!(r#""tools":[{SERVER},{CLIENT}],"tool_choice":{{"type":"auto"}}}}"#);
    assert_sent(
        forwarding(),
        format!(r#"{{"model":"auto",{tools}"#).as_bytes(),
        format!(r#"{{"model":"served",{tools}"#).as_bytes(),
    )
    .await;
}

#[tokio::test]
async fn tool_references_become_text_beside_any_dropped_tool() {
    let history = r#""messages":[{"role":"user","content":[{"type":"tool_result","content":[{"type":"tool_reference","tool_name":"Grep"}]}]}]"#;
    let text = history.replace(
        r#"{"type":"tool_reference","tool_name":"Grep"}"#,
        r#"{"type":"text","text":"Loaded deferred tool: Grep"}"#,
    );
    let plain = format!(r#"{{"model":"m",{history}}}"#);
    let rewritten = format!(r#"{{"model":"m",{text}}}"#);
    let door = Door::new(false, true);
    assert_sent(door, plain.as_bytes(), rewritten.as_bytes()).await;
    assert_sent(forwarding(), plain.as_bytes(), plain.as_bytes()).await;
    for (tools, kept) in [
        (format!("[{SERVER}]"), String::new()),
        (
            format!("[{CLIENT},{SERVER}]"),
            format!(r#","tools":[{CLIENT}]"#),
        ),
    ] {
        let both = format!(r#"{{"model":"m","tools":{tools},{history}}}"#);
        let expected = format!(r#"{{"model":"m"{kept},{text}}}"#);
        assert_sent(Door::new(true, true), both.as_bytes(), expected.as_bytes()).await;
    }
}

#[tokio::test]
async fn a_declared_length_is_kept_only_for_a_body_sent_as_it_came() {
    let edited = format!(r#"{{"model":"m","tools":[{SERVER}]}}"#);
    let auto = r#"{"model":"auto"}"#.to_owned();
    let kept = format!(r#"{{"model":"m","tools":[{CLIENT}]}}"#);
    for (door, body, declared) in [
        (dropping(), &edited, false),
        (dropping(), &kept, true),
        (forwarding(), &auto, false),
        (forwarding(), &kept, true),
    ] {
        let length = body.len().to_string();
        let headers = [("content-length", length.as_str()), ("x-kept", "1")];
        let sent = full_body(Bytes::from(body.clone()));
        door.send_as("local", "session", &headers, sent).await;
        let headers = door.provider.headers.lock().unwrap()[0].clone();
        assert_eq!(headers.contains_key("content-length"), declared, "{body}");
        assert_eq!(headers["x-kept"], "1");
    }
}

// What is refused, with nothing sent.

#[tokio::test]
async fn a_body_two_parsers_would_read_differently_is_refused() {
    for body in [
        r#"{"model":"auto","pad":1,"model":"x"}"#,
        r#"{"model":"auto","model":7}"#,
        "\u{feff}{\"model\":\"auto\",\"model\":\"other\"}",
    ] {
        for door in [dropping(), forwarding()] {
            door.send(body).await.assert_refused(400, "ambiguous");
        }
    }
    for body in [
        r#"{"model":"auto",garbage,"tools":[]}"#,
        r#"{"model":"auto","max_tokens":5"#,
    ] {
        for door in [dropping(), forwarding()] {
            let refused = door.send(body).await;
            refused.assert_refused(400, "is not a JSON object");
        }
    }
    let tools = format!(r#"{{"tools":[{SERVER}],"tools":[],"model":"m"}}"#);
    dropping().send(&tools).await.assert_refused(400, "tools");
    assert_sent(forwarding(), tools.as_bytes(), tools.as_bytes()).await;

    let messages = r#"{"model":"m","messages":[{"content":[{"type":"tool_reference","type":"text","tool_name":"Grep"}]}]}"#;
    let refused = Door::new(false, true).send(messages).await;
    refused.assert_refused(400, "ambiguous at");
}

/// A body of `length` bytes that names a model.
fn body_of(length: usize, model: &str) -> String {
    let head = format!(r#"{{"model":"{model}","pad":""#);
    format!("{head}{}\"}}", "x".repeat(length - head.len() - 2))
}

#[tokio::test]
async fn a_body_is_read_whole_up_to_the_limit_and_refused_past_it() {
    assert_eq!(MESSAGES_BODY_LIMIT_BYTES, 128 * 1024 * 1024);
    for door in [dropping, || Door::new(false, true)] {
        let whole = body_of(LIMIT, "m");
        assert_sent(door(), whole.as_bytes(), whole.as_bytes()).await;
        let over = door().send(body_of(LIMIT + 1, "m")).await;
        over.assert_refused(413, "local");
    }
    let over = forwarding().send(body_of(LIMIT + 1, "auto")).await;
    over.assert_refused(413, "local");
}

#[tokio::test]
async fn a_declared_length_past_the_limit_is_refused_before_the_body_is_read() {
    let over = (LIMIT + 1).to_string();
    let declared = [("content-length", over.as_str())];
    let (upload, body) = upload();
    let door = dropping();
    let sent = door.send_as("local", "session", &declared, body);
    sent.await.assert_refused(413, "local");
    // The upload is drained, so a client still sending is not left stalled.
    for _ in 0..64 {
        let piece = Ok(Bytes::from_static(b"still sending"));
        upload.send(piece).await.expect("the body is read on");
    }

    let exact = LIMIT.to_string();
    let declared = [("content-length", exact.as_str())];
    let body = full_body(Bytes::from(body_of(LIMIT, "m")));
    let door = dropping();
    let sent = door.send_as("local", "session", &declared, body);
    assert_eq!(sent.await.status(), Some(200));
}

#[tokio::test]
async fn an_encoded_body_is_refused_as_one_the_door_cannot_read() {
    for door in [dropping(), forwarding(), Door::new(false, true)] {
        let headers = [("content-encoding", "gzip")];
        let (upload, body) = upload();
        let sent = door.send_as("local", "session", &headers, body).await;
        sent.assert_refused(415, "gzip");
        for _ in 0..64 {
            let piece = Ok(Bytes::from_static(b"still sending"));
            upload.send(piece).await.expect("the body is read on");
        }
    }
}

type Upload = mpsc::Sender<Result<Bytes, std::io::Error>>;

/// A body that holds one unread piece at a time and ends when its sender is dropped.
fn upload() -> (Upload, BoxBody) {
    let (sender, receiver) = mpsc::channel(1);
    (sender, channel_body(receiver))
}

#[tokio::test]
async fn a_request_that_needs_no_edit_is_sent_on_while_its_body_still_arrives() {
    let (upload, body) = upload();
    let door = Arc::new(forwarding());
    let serving = Arc::clone(&door);
    let served = tokio::spawn(async move { serving.send_as("local", "session", &[], body).await });
    let head = Bytes::from_static(br#"{"model":"m","messages":["#);
    upload.send(Ok(head)).await.unwrap();
    while door.provider.headers.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    upload.send(Ok(Bytes::from_static(b"]}"))).await.unwrap();
    drop(upload);
    let sent = served.await.unwrap();
    assert_eq!(sent.bodies[0], br#"{"model":"m","messages":[]}"#.as_slice());
}

// An answer that says the model is unknown.

#[tokio::test]
async fn an_unknown_model_is_looked_up_again_and_the_request_sent_once_more() {
    for (status, text) in [
        (400, MISSING),
        (404, MISSING),
        (404, r#"{"message":"model not found"}"#),
        (400, r#"{"detail":"no such model"}"#),
        (400, "unknown model"),
    ] {
        let pieces = text.as_bytes().chunks(7).map(Bytes::copy_from_slice);
        let refusal = Answer {
            writes: pieces.collect(),
            ..Answer::new(status, "")
        };
        let door = forwarding().answering(vec![refusal]);
        let sent = door.send(r#"{"model":"auto"}"#).await;
        assert_eq!((sent.status(), sent.answer()), (Some(200), "ok".to_owned()));
        assert_eq!(
            sent.bodies,
            [r#"{"model":"served"}"#, r#"{"model":"later"}"#]
        );
        assert_eq!(*door.list.1.lock().unwrap(), [false, true]);
        assert_eq!(*door.told.lock().unwrap(), ["served", "later"]);
        let logs = door.logs();
        assert_eq!(logs.len(), 1);
        assert!(
            logs[0].contains("\"served\"") && logs[0].contains("\"later\""),
            "{}",
            logs[0]
        );
    }
}

#[tokio::test]
async fn a_second_unknown_model_answer_is_the_clients() {
    let twice = vec![Answer::new(400, MISSING), Answer::new(404, MISSING)];
    let door = forwarding().answering(twice);
    let sent = door.send(r#"{"model":"auto"}"#).await;
    assert_eq!(sent.status(), Some(404));
    assert_eq!(sent.bodies.len(), 2);
}

#[tokio::test]
async fn any_other_answer_reaches_the_client_as_it_came_with_one_request_sent() {
    let encoded = Answer {
        headers: vec![("content-encoding", "gzip")],
        ..Answer::new(400, MISSING)
    };
    for answer in [
        Answer::new(401, MISSING),
        Answer::new(422, MISSING),
        Answer::new(500, MISSING),
        Answer::new(400, r#"{"error":{"message":"max_tokens is too large"}}"#),
        encoded,
    ] {
        let door = forwarding().answering(vec![answer.clone()]);
        let sent = door.send(r#"{"model":"auto"}"#).await;
        assert_eq!(sent.status(), Some(answer.status));
        assert_eq!(sent.answer().as_bytes(), answer.writes[0]);
        assert_eq!(sent.bodies.len(), 1);
        assert_eq!(*door.list.1.lock().unwrap(), [false]);
        assert_eq!(sent.client.events.lock().unwrap().last(), Some(&"end"));
    }
}

#[tokio::test]
async fn an_unknown_model_answer_stands_when_the_list_still_names_that_model() {
    let door = forwarding()
        .listing(Ok(["served", "served"]))
        .answering(vec![Answer::new(400, MISSING)]);
    let sent = door.send(r#"{"model":"auto"}"#).await;
    assert_eq!((sent.status(), sent.bodies.len()), (Some(400), 1));
    assert_eq!(sent.answer(), MISSING);
    assert_eq!(*door.told.lock().unwrap(), ["served"]);
}

#[tokio::test]
async fn a_model_list_that_cannot_be_read_answers_for_the_request() {
    let sent = forwarding().listing(Err(502));
    let sent = sent.send(r#"{"model":"auto"}"#).await;
    sent.assert_refused(502, "the list cannot be read");
}

#[tokio::test]
async fn an_error_is_held_back_to_be_read_only_up_to_its_bound() {
    assert_eq!(HELD_ANSWER_LIMIT_BYTES, 64 * 1024);
    let of = |length: usize| {
        let text = format!("model not found{}", " ".repeat(length - 15));
        vec![Answer::new(400, &text)]
    };
    let at = forwarding().answering(of(HELD_ANSWER_LIMIT_BYTES));
    assert_eq!(at.send(r#"{"model":"auto"}"#).await.bodies.len(), 2);

    let past = forwarding().answering(of(HELD_ANSWER_LIMIT_BYTES + 1));
    let sent = past.send(r#"{"model":"auto"}"#).await;
    assert_eq!((sent.status(), sent.bodies.len()), (Some(400), 1));
    assert_eq!(sent.answer().len(), HELD_ANSWER_LIMIT_BYTES + 1);
    let events = sent.client.events.lock().unwrap().clone();
    assert_eq!(events, ["head", "flush", "body", "end"]);
}

#[tokio::test]
async fn the_model_choice_a_provider_reports_reaches_the_client_past_a_held_answer() {
    for model in ["m", "auto"] {
        let door = forwarding().answering(vec![Answer::new(400, "no")]);
        let choice = ModelChoice {
            requested: "fast".to_owned(),
            providers: vec!["local".to_owned()],
        };
        *door.provider.choice.lock().unwrap() = Some(choice.clone());
        let sent = door.send(format!(r#"{{"model":"{model}"}}"#)).await;
        assert_eq!(*sent.client.choice.lock().unwrap(), Some(choice));
    }
}

// The line that says what was taken out.

#[tokio::test]
async fn what_was_taken_out_is_logged_once_for_each_provider_and_session() {
    let door = Door::new(true, true);
    let body = format!(
        r#"{{"model":"m","tools":[{SERVER}],"messages":[{{"content":[{{"type":"tool_reference","tool_name":"Grep"}}]}}]}}"#
    );
    let send = async |provider: &str, session: &str| {
        let body = full_body(Bytes::from(body.clone()));
        door.send_as(provider, session, &[], body).await;
        std::mem::take(&mut *door.logs.lock().unwrap())
    };
    let first = send("local", "one").await;
    assert_eq!(first.len(), 2);
    assert!(first[0].contains("drops tools") && first[0].contains("web_search"));
    assert!(first[1].contains("tool_reference") && first[1].contains("Grep"));
    assert!(send("local", "one").await.is_empty());
    // One session's provider, and another's whose names run together the same way.
    assert_eq!(send("loca", "lone").await.len(), 2);
    // The bound holds two records, both the last request's, so the first session's are forgotten.
    assert_eq!(send("local", "one").await.len(), 2);
}

#[tokio::test]
async fn the_log_names_a_bounded_number_of_tools_each_on_one_line() {
    let logged = async |tools: Vec<String>| {
        let door = dropping();
        let body = format!(r#"{{"model":"m","tools":[{}]}}"#, tools.join(","));
        door.send(body).await;
        let logs = door.logs();
        assert_eq!(logs.len(), 1);
        logs[0].clone()
    };
    let named = |count: usize, name: &str| {
        (0..count)
            .map(|index| format!(r#"{{"type":"t","name":"{name}{index}"}}"#))
            .collect()
    };
    let all = logged(named(MAX_LOGGED_TOOLS, "n")).await;
    assert!(all.contains("n15") && !all.contains(" more"), "{all}");
    let more = logged(named(MAX_LOGGED_TOOLS + 1, "n")).await;
    assert!(
        more.contains("and 1 more") && !more.contains("n16"),
        "{more}"
    );
    let long = logged(named(200, &"n".repeat(200))).await;
    assert!(long.contains("and 184 more"));
    assert!(!long.contains(&"n".repeat(200)), "a name is cut");
    let control = vec![r#"{"type":"x","name":"a\nb\u001b[31m"}"#.to_owned()];
    assert!(!logged(control).await.contains(char::is_control));
}
