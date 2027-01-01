use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use agent_shim_net::http_client::{channel_body, full_body};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method};
use http_body_util::BodyExt;
use tokio::sync::{oneshot, watch};

use super::*;
use crate::pipeline::ServedModelReport;
use crate::route::{FrontDoorRoute, RoutedResponse};
use crate::state::MainLoopRouteStore;

const LAUNCH: FrontDoorLaunch = FrontDoorLaunch {
    pid: 7,
    started_at: 1,
};

#[derive(Default)]
struct MemoryStore(Mutex<BTreeMap<u32, RouteContext>>);

impl MainLoopRouteStore for MemoryStore {
    fn read(
        &self,
        launch: FrontDoorLaunch,
        _log: &dyn Fn(&str),
    ) -> Result<Option<RouteContext>, LocalStateFault> {
        Ok(self.0.lock().unwrap().get(&launch.pid).cloned())
    }

    fn write(&self, launch: FrontDoorLaunch, context: &RouteContext) -> Result<(), String> {
        self.0.lock().unwrap().insert(launch.pid, context.clone());
        Ok(())
    }

    fn identity(&self, launch: FrontDoorLaunch, _log: &dyn Fn(&str)) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .get(&launch.pid)
            .map(|context| format!("{context:?}"))
    }
}

struct NamedRoute(String);

impl FrontDoorRoute for NamedRoute {
    fn name(&self) -> &str {
        &self.0
    }

    fn headroom_eligible(&self) -> bool {
        false
    }

    fn headroom_upstream(&self) -> Option<&str> {
        None
    }

    fn serve<'a>(
        &'a self,
        _request: RoutedRequest,
        _response: Arc<dyn RoutedResponse>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }
}

/// What the resolver was asked to serve: the target and the body.
type Asked = Arc<Mutex<Vec<(String, String)>>>;

struct World {
    follow: ResolveRouteFn,
    record: Arc<MainLoopRouteRecord>,
    asked: Asked,
    reports: Arc<Mutex<Vec<ServedModelReport>>>,
    /// Resolutions of the next requests wait for these, in order.
    holds: Arc<Mutex<VecDeque<oneshot::Receiver<()>>>>,
}

/// A resolver that serves any request where its path says, taking `<provider>/<model>` as a qualified name for the providers `z` and `other`, over a provider `z` that maps every Claude name to `glm`.
fn world(rename: RenameModelFn) -> World {
    let record = Arc::new(MainLoopRouteRecord::new(
        Arc::new(|launch| launch == LAUNCH),
        Arc::new(MemoryStore::default()),
        Arc::new(|_| {}),
    ));
    let asked = Asked::default();
    let reports = Arc::new(Mutex::new(Vec::new()));
    let holds = Arc::new(Mutex::new(VecDeque::<oneshot::Receiver<()>>::new()));
    let resolve: ResolveRouteFn = {
        let (asked, reports, holds) = (asked.clone(), Arc::clone(&reports), Arc::clone(&holds));
        Arc::new(move |mut request| {
            let (asked, reports) = (asked.clone(), Arc::clone(&reports));
            let hold = holds.lock().unwrap().pop_front();
            Box::pin(async move {
                if let Some(hold) = hold {
                    hold.await.unwrap();
                }
                let body = request.body.collect().await.unwrap().to_bytes();
                let text = String::from_utf8(body.to_vec()).unwrap();
                let model = serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|value| value["model"].as_str().map(str::to_owned));
                let mut served_model = model.clone();
                if let Some((provider @ ("z" | "other"), named)) =
                    model.as_deref().and_then(|model| model.split_once('/'))
                {
                    request.url = format!("/providers/{provider}{}", request.url);
                    served_model = Some(named.to_owned());
                }
                asked.lock().unwrap().push((request.url.clone(), text));
                request.body = full_body(body);
                let report = ServedModelReport::default();
                reports.lock().unwrap().push(report.clone());
                RouteResolution::Ok(Box::new(ResolvedRoute {
                    route: Arc::new(NamedRoute(request.url.clone())),
                    request: Some(request),
                    model_choice: None,
                    requested_model: model,
                    served_model,
                    served_model_report: Some(report),
                }))
            })
        })
    };
    let follow = following_main_loop(
        resolve,
        MainLoopRoutingDeps {
            record: Arc::clone(&record),
            provider_mapping: Arc::new(|provider, _, requested| {
                let choice = if provider == "z" && is_bare_claude_name(requested) {
                    MappedModel::Mapped("glm".to_owned())
                } else {
                    MappedModel::AsIs
                };
                Ok((choice, Some(format!("{provider} key"))))
            }),
            defines_provider: Arc::new(|_| Ok(false)),
            rename,
            body_limit_bytes: 1_000_000,
            log: Arc::new(|_| {}),
        },
    );
    World {
        follow,
        record,
        asked,
        reports,
        holds,
    }
}

fn plain() -> World {
    world(Arc::new(|_, _, _, _| Ok(RenameOutcome::Unchanged)))
}

fn request(url: &str, class: &'static str, body: impl Into<Bytes>) -> RoutedRequest {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-claude-code-request-class",
        HeaderValue::from_static(class),
    );
    RoutedRequest {
        method: Method::POST,
        url: url.to_owned(),
        headers,
        body: full_body(body),
        abort: watch::channel(false).1,
        session: SessionIdentity {
            launch: Some(LAUNCH),
            session_id: Some("s-1".to_owned()),
            ..SessionIdentity::default()
        },
        door_scoped: false,
    }
}

fn naming(class: &'static str, model: &str) -> RoutedRequest {
    request("/v1/messages", class, format!(r#"{{"model":"{model}"}}"#))
}

impl World {
    async fn send(&self, request: RoutedRequest) -> RouteResolution {
        (self.follow)(request).await
    }

    /// Sends a request that must be served, and returns where and with what body.
    async fn served(&self, request: RoutedRequest) -> (String, String) {
        let resolution = self.send(request).await;
        assert!(
            matches!(resolution, RouteResolution::Ok(_)),
            "{resolution:?}"
        );
        self.asked.lock().unwrap().last().unwrap().clone()
    }

    fn context(&self) -> RouteContext {
        self.record
            .route_of(LAUNCH)
            .unwrap()
            .expect("a recorded context")
    }

    fn report(&self, index: usize, model: &str) {
        let report = self.reports.lock().unwrap()[index].clone();
        let listener = report.listener.lock().unwrap().clone();
        listener.expect("a listener")(model);
    }
}

fn on(provider: &str) -> LaunchRouteKind {
    LaunchRouteKind::Provider {
        provider: provider.to_owned(),
    }
}

fn to_z() -> (String, String) {
    (
        "/providers/z/v1/messages".to_owned(),
        r#"{"model":"glm"}"#.to_owned(),
    )
}

#[tokio::test]
async fn a_claude_name_goes_to_the_provider_the_main_loop_is_on_whatever_the_class() {
    let world = plain();
    world.served(naming("main", "z/glm-5")).await;
    for class in ["main", "auxiliary", "subagent", "compaction"] {
        assert_eq!(
            world.served(naming(class, "claude-haiku-4-5")).await,
            to_z(),
            "{class}"
        );
    }
    let context = world.context();
    assert_eq!(context.kind, on("z"));
    assert_eq!(context.credential.as_deref(), Some("z key"));
    assert_eq!(context.requested_model.as_deref(), Some("claude-haiku-4-5"));
    assert_eq!(context.served_model.as_deref(), Some("glm"));
}

#[tokio::test]
async fn a_session_that_chose_no_provider_stays_on_the_anthropic_route() {
    let world = plain();
    for class in ["auxiliary", "main"] {
        let (url, _) = world.served(naming(class, "claude-opus-4-8")).await;
        assert_eq!(url, "/v1/messages", "{class}");
    }
    let context = world.context();
    assert_eq!(context.kind, LaunchRouteKind::Anthropic);
    assert_eq!(context.credential.as_deref(), Some("the launch's login"));
}

#[tokio::test]
async fn an_anthropic_name_goes_back_to_the_anthropic_route_and_only_the_main_loop_moves_there() {
    let world = plain();
    world.served(naming("main", "z/glm-5")).await;
    let back = (
        "/v1/messages".to_owned(),
        r#"{"model":"claude-opus-4-8"}"#.to_owned(),
    );
    let name = "anthropic/claude-opus-4-8";
    assert_eq!(world.served(naming("subagent", name)).await, back);
    assert_eq!(world.context().kind, on("z"));
    assert_eq!(world.served(naming("main", name)).await, back);
    let context = world.context();
    assert_eq!(context.kind, LaunchRouteKind::Anthropic);
    assert_eq!(context.requested_model.as_deref(), Some(name));
    assert_eq!(context.served_model.as_deref(), Some("claude-opus-4-8"));
}

#[tokio::test]
async fn a_name_that_chooses_no_route_is_served_by_the_provider_and_records_nothing() {
    let world = plain();
    world.served(naming("main", "z/glm-5")).await;
    let before = world.context();
    let (url, body) = world.served(naming("main", "typo")).await;
    assert_eq!(url, "/providers/z/v1/messages");
    assert_eq!(body, r#"{"model":"typo"}"#);
    assert_eq!(world.context(), before);
}

#[tokio::test]
async fn a_request_that_is_no_turn_follows_the_context_and_leaves_it() {
    let world = plain();
    world.served(naming("main", "z/glm-5")).await;
    let before = world.context();
    let (url, body) = world
        .served(request("/v1/messages/batches", "main", "{}"))
        .await;
    assert_eq!(url, "/providers/z/v1/messages/batches");
    assert_eq!(body, "{}");
    assert_eq!(world.context(), before);
}

#[tokio::test]
async fn a_session_launched_on_a_provider_routes_as_the_resolver_does() {
    let world = plain();
    let mut request = naming("main", "claude-opus-4-8");
    request.session.provider = Some("z".to_owned());
    let (url, _) = world.served(request).await;
    assert_eq!(url, "/v1/messages");
    assert_eq!(world.record.route_of(LAUNCH).unwrap(), None);
}

#[tokio::test]
async fn a_name_an_override_moved_goes_back_to_the_chosen_provider_once_none_applies() {
    let covered = Arc::new(Mutex::new(false));
    let world = world({
        let covered = Arc::clone(&covered);
        Arc::new(move |model, _, main, _| {
            Ok(
                if *covered.lock().unwrap() && main && is_bare_claude_name(model) {
                    RenameOutcome::Renamed {
                        name: "other/m".to_owned(),
                        overridden: true,
                        on_anthropic: false,
                    }
                } else {
                    RenameOutcome::Unchanged
                },
            )
        })
    });
    world.served(naming("main", "z/glm-5")).await;
    *covered.lock().unwrap() = true;
    world.served(naming("main", "claude-opus-4-8")).await;
    let moved = world.context();
    assert_eq!(moved.kind, on("other"));
    assert!(moved.moved_by_override);
    assert_eq!(moved.chosen_provider.as_deref(), Some("z"));
    assert_eq!(moved.requested_model.as_deref(), Some("claude-opus-4-8"));
    *covered.lock().unwrap() = false;
    assert_eq!(
        world.served(naming("main", "claude-opus-4-8")).await,
        to_z()
    );
    let back = world.context();
    assert_eq!(back.kind, on("z"));
    assert!(!back.moved_by_override);
}

#[test]
fn a_session_route_is_the_one_the_person_chose_and_never_an_overrides() {
    let context = |provider: Option<&str>, moved_by_override, chosen: Option<&str>| RouteContext {
        kind: provider.map_or(LaunchRouteKind::Anthropic, on),
        moved_by_override,
        chosen_provider: chosen.map(str::to_owned),
        ..RouteContext::anthropic()
    };
    for (what, launched, context, expected) in [
        (
            "launched on a provider",
            Some("m"),
            Some(context(Some("z"), true, None)),
            Some("m"),
        ),
        (
            "moved to a provider by the person",
            None,
            Some(context(Some("z"), false, None)),
            Some("z"),
        ),
        (
            "moved to a provider by an override",
            None,
            Some(context(Some("z"), true, None)),
            None,
        ),
        (
            "moved off the chosen provider by an override",
            None,
            Some(context(None, true, Some("z"))),
            Some("z"),
        ),
        (
            "moved from the chosen provider to another by an override",
            None,
            Some(context(Some("m"), true, Some("z"))),
            Some("z"),
        ),
        (
            "on the Anthropic route",
            None,
            Some(context(None, false, None)),
            None,
        ),
        ("without a context", None, None, None),
    ] {
        assert_eq!(
            session_route_provider(launched, context.as_ref()).as_deref(),
            expected,
            "{what}"
        );
    }
}

#[tokio::test]
async fn every_rewrite_refuses_a_body_that_names_the_model_twice() {
    let world = world(Arc::new(|model, _, _, _| {
        let renamed = |name: &str, overridden, on_anthropic| RenameOutcome::Renamed {
            name: name.to_owned(),
            overridden,
            on_anthropic,
        };
        Ok(match model {
            "claude-renamed" => renamed("z/glm-5", true, false),
            "claude-moved" => renamed("claude-opus-4-8", true, true),
            "claude-selector" => renamed("z/glm-5", false, false),
            _ => RenameOutcome::Unchanged,
        })
    }));
    world.served(naming("main", "z/glm-5")).await;
    for (class, model) in [
        ("main", "claude-opus-4-8"),
        ("auxiliary", "claude-haiku-4-5"),
        ("main", "anthropic/claude-opus-4-8"),
        ("auxiliary", "anthropic/claude-haiku-4-5"),
        ("main", "claude-renamed"),
        ("main", "claude-moved"),
        ("main", "claude-selector"),
    ] {
        let body = format!(r#"{{"model":"{model}","model":"{model}"}}"#);
        let answered = world.send(request("/v1/messages", class, body)).await;
        assert!(
            matches!(&answered, RouteResolution::Err { status: 400, message } if message == AMBIGUOUS_MODEL_MESSAGE),
            "{class} {model}: {answered:?}"
        );
    }
    // Nothing is rewritten here, so the body is forwarded as it came.
    let doubled = r#"{"model":"typo","model":"typo"}"#;
    let (_, body) = world.served(request("/v1/messages", "main", doubled)).await;
    assert_eq!(body, doubled);
}

#[tokio::test]
async fn a_late_report_is_recorded_only_while_its_request_is_the_latest() {
    let world = plain();
    world.served(naming("main", "z/auto")).await;
    assert_eq!(world.context().served_model, None);
    for model in ["m1", "m2"] {
        world.report(0, model);
        assert_eq!(world.context().served_model.as_deref(), Some(model));
    }
    world.served(naming("main", "other/m")).await;
    world.report(0, "m3");
    let context = world.context();
    assert_eq!(context.kind, on("other"));
    assert_eq!(context.served_model.as_deref(), Some("m"));
}

#[tokio::test]
async fn a_request_that_finishes_late_does_not_overwrite_a_later_one() {
    let world = plain();
    let (release, hold) = oneshot::channel();
    world.holds.lock().unwrap().push_back(hold);
    let slow = tokio::spawn((world.follow)(naming("main", "z/slow")));
    while !world.holds.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    world.served(naming("main", "z/fast")).await;
    release.send(()).unwrap();
    slow.await.unwrap();
    assert_eq!(world.context().requested_model.as_deref(), Some("z/fast"));
}

#[tokio::test]
async fn requests_are_ordered_by_arrival_and_not_by_when_their_heads_were_read() {
    let world = plain();
    let (body, chunks) = tokio::sync::mpsc::channel(1);
    let mut early = naming("main", "unread");
    early.body = channel_body(chunks);
    let mut early = (world.follow)(early);
    assert!(futures_poll_once(&mut early).await);
    world.served(naming("main", "z/later")).await;
    body.send(Ok(Bytes::from_static(br#"{"model":"z/early"}"#)))
        .await
        .unwrap();
    drop(body);
    early.await;
    assert_eq!(world.context().requested_model.as_deref(), Some("z/later"));
}

/// Polls `future` once, and says whether it is still waiting.
async fn futures_poll_once<F: Future + Unpin>(future: &mut F) -> bool {
    std::future::poll_fn(|context| {
        std::task::Poll::Ready(Pin::new(&mut *future).poll(context).is_pending())
    })
    .await
}

#[tokio::test]
async fn a_bare_tier_alias_or_a_qualified_name_is_never_what_a_tier_resolves_to() {
    let world = plain();
    world.record.note_claude_name(LAUNCH, "sonnet");
    world.record.note_claude_name(LAUNCH, "claude-sonnet-4-5/x");
    assert_eq!(world.record.claude_name_of(LAUNCH, "sonnet"), None);
    world.record.note_claude_name(LAUNCH, "claude-sonnet-4-5");
    assert_eq!(
        world.record.claude_name_of(LAUNCH, "sonnet").as_deref(),
        Some("claude-sonnet-4-5")
    );
}
