//! Where each inference request of a session launched on no provider goes, and what its main loop's context records.
//!
//! A session picks a provider by model name (`/model <provider>/<model>`), after which its context names that provider. A bare Claude name, which no provider claims, follows the context: it is sent to that provider under the provider's own tier mapping, so neither the main loop nor a helper (a title, a compaction, a subagent) reaches the launch's Anthropic login by naming a Claude model.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use agent_shim_core::models::{is_bare_claude_name, without_context_marker};
use agent_shim_core::selectors::ANTHROPIC_ROUTE_NAME;
use agent_shim_core::stores::AUTO_MODEL;

use crate::codex::extract_pathname;

use crate::pipeline::{ResolveRouteFn, ResolvedRoute, RouteResolution};
use crate::provider_route::{
    ANTHROPIC_PREFIX, LocalStateFault, MainLoopRouteRecord, MappedModel, RenameModelFn,
    RenameOutcome, pct_encode_component, with_model_in_head,
};
use crate::request_scan::{REQUEST_SCAN_CAP_BYTES, RequestScan, abandon_body, scan_request_head};
use crate::route::{
    PROVIDER_PATH_PREFIX, RoutedRequest, SessionIdentity, declared_length,
    is_messages_inference_path, is_messages_request, parse_provider_path, request_class_of,
};
use crate::state::{FrontDoorLaunch, LaunchRouteKind, MAX_CONTEXT_TEXT_LENGTH, RouteContext};
use crate::top_level_json::AMBIGUOUS_MODEL_MESSAGE;

const MAIN_REQUEST_CLASS: &str = "main";

/// What a provider does with a requested model for a session id, and the credential it uses, from the provider's file read once for this request.
pub type ProviderMappingFn = Arc<
    dyn Fn(&str, Option<&str>, &str) -> Result<(MappedModel, Option<String>), LocalStateFault>
        + Send
        + Sync,
>;

/// Whether a provider file defines a name: `anthropic/<model>` names the Anthropic route only when no provider is called `anthropic`.
pub type DefinesProviderFn = Arc<dyn Fn(&str) -> Result<bool, LocalStateFault> + Send + Sync>;

/// What [`following_main_loop`] reads.
pub struct MainLoopRoutingDeps {
    pub record: Arc<MainLoopRouteRecord>,
    pub provider_mapping: ProviderMappingFn,
    pub defines_provider: DefinesProviderFn,
    /// Replaces a Messages request's model name with the one it is routed by before anything else reads it.
    pub rename: RenameModelFn,
    /// A body that declares more than this is left to the resolver, which refuses it before reading any of it.
    pub body_limit_bytes: usize,
    /// Told why a request was refused for local state that could not be read.
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
}

/// The provider of the route a session itself chose: the one it was launched on, else the one its context names, else, for a context a route override made, the one chosen before the override moved it.
#[must_use]
pub fn session_route_provider(
    launch_provider: Option<&str>,
    context: Option<&RouteContext>,
) -> Option<String> {
    if let Some(provider) = launch_provider {
        return Some(provider.to_owned());
    }
    let context = context?;
    if context.moved_by_override {
        return context.chosen_provider.clone();
    }
    provider_of(context)
}

fn provider_of(context: &RouteContext) -> Option<String> {
    match &context.kind {
        LaunchRouteKind::Provider { provider } => Some(provider.clone()),
        LaunchRouteKind::Anthropic => None,
    }
}

fn refusal(status: u16, message: impl Into<String>) -> RouteResolution {
    RouteResolution::Err {
        status,
        message: message.into(),
    }
}

/// The login the Anthropic route uses for a session, by name.
fn login_of(session: &SessionIdentity) -> String {
    session.identity.as_ref().map_or_else(
        || "the launch's login".to_owned(),
        |identity| format!("identity {identity} login"),
    )
}

/// The text of a name, or none when it is too long to keep in the context: a name is a fact about the route, never worth a rejected file.
fn bounded_name(text: Option<&str>) -> Option<String> {
    text.filter(|text| !text.is_empty() && text.chars().count() <= MAX_CONTEXT_TEXT_LENGTH)
        .map(str::to_owned)
}

/// The model a provider route is recorded as sent before the route has reported one: `auto` asks the server to name the model, so nothing is recorded until the route says which.
fn unless_auto(model: Option<String>) -> Option<String> {
    model.filter(|model| model != AUTO_MODEL)
}

/// The facts of a served request's context, but for the model served, which a route may learn only when it serves.
#[derive(Clone)]
struct ContextFacts {
    kind: LaunchRouteKind,
    credential: Option<String>,
    requested: Option<String>,
    /// Set when an override placed the request: the context the session was in, from which the route the session itself chose is kept, so it goes back there once the override no longer applies.
    overridden_from: Option<Option<RouteContext>>,
}

impl ContextFacts {
    fn context(&self, served: Option<&str>) -> RouteContext {
        RouteContext {
            kind: self.kind.clone(),
            credential: bounded_name(self.credential.as_deref()),
            requested_model: bounded_name(self.requested.as_deref()),
            served_model: bounded_name(served),
            moved_by_override: self.overridden_from.is_some(),
            chosen_provider: self
                .overridden_from
                .as_ref()
                .and_then(|context| session_route_provider(None, context.as_ref())),
        }
    }
}

/// A request the main loop's context governs: its place in the launch's order and the context as it stood, taken when the request arrives and before anything is awaited, so a request whose head is read late cannot out-record one that arrived after it.
struct Arrival {
    launch: FrontDoorLaunch,
    ticket: u64,
    current: Option<RouteContext>,
}

/// Where a request was placed, and what is worth recording about it.
struct Placed {
    resolution: RouteResolution,
    served: Option<String>,
    credential: Option<String>,
}

impl Placed {
    fn refused(resolution: RouteResolution) -> Self {
        Self {
            resolution,
            served: None,
            credential: None,
        }
    }
}

/// What renaming a request's model made of it.
struct Renamed {
    request: RoutedRequest,
    /// The name the request asked for, when it was replaced.
    asked: Option<String>,
    overridden: bool,
    /// The name the door placed on the Anthropic route of the session's own login, when it did.
    own_login: Option<String>,
}

struct Following {
    resolve: ResolveRouteFn,
    deps: MainLoopRoutingDeps,
}

impl Following {
    fn fault(&self, fault: &LocalStateFault) -> RouteResolution {
        fault.refusal(&*self.deps.log)
    }

    /// Records the context of a main-loop request under its ticket, and again with the model the route reports sending. A late report or a request that finishes late never overwrites the context of a request that arrived after it.
    fn record_serving(
        &self,
        arrival: &Arrival,
        resolved: &ResolvedRoute,
        facts: ContextFacts,
        served: Option<&str>,
    ) {
        let (launch, ticket) = (arrival.launch, arrival.ticket);
        self.deps
            .record
            .record(launch, facts.context(served), Some(ticket));
        if let Some(report) = &resolved.served_model_report
            && let Ok(mut listener) = report.listener.lock()
        {
            let record = Arc::clone(&self.deps.record);
            *listener = Some(Arc::new(move |sent: &str| {
                record.record(launch, facts.context(Some(sent)), Some(ticket));
            }));
        }
    }

    /// The head of `request`, inspected for a second model field, which only a rewrite waits for: it changes only the first of two, so a request that names the field twice is refused where it would be rewritten.
    async fn head_to_rewrite(request: RoutedRequest) -> Result<RequestScan, RouteResolution> {
        let scan = scan_request_head(request, false, Some(REQUEST_SCAN_CAP_BYTES), None).await;
        if scan.has_several_model_fields() {
            abandon_body(scan.replayed.body);
            return Err(refusal(400, AMBIGUOUS_MODEL_MESSAGE));
        }
        Ok(scan)
    }

    fn rewritten(scan: RequestScan, model: &str) -> RoutedRequest {
        let head = scan.head_bytes_buf();
        with_model_in_head(scan.replayed, &head, model)
    }

    /// `base` placed on the Anthropic route under its bare model name, for a request that asked for `requested` as `anthropic/<model>`.
    async fn to_anthropic(&self, base: RoutedRequest, requested: &str) -> Placed {
        let served = requested
            .strip_prefix(ANTHROPIC_PREFIX)
            .unwrap_or(requested)
            .to_owned();
        // `anthropic/` alone names no model, and the Anthropic route would be sent an empty one.
        if without_context_marker(&served).trim().is_empty() {
            abandon_body(base.body);
            return Placed::refused(refusal(
                400,
                format!(
                    "the model name {} names no model after {}: write {ANTHROPIC_PREFIX}<model>",
                    serde_json::Value::from(requested),
                    serde_json::Value::from(ANTHROPIC_PREFIX)
                ),
            ));
        }
        let scan = match Self::head_to_rewrite(base).await {
            Ok(scan) => scan,
            Err(refused) => return Placed::refused(refused),
        };
        let mut resolution = (self.resolve)(Self::rewritten(scan, &served)).await;
        if let RouteResolution::Ok(resolved) = &mut resolution {
            resolved.requested_model = Some(requested.to_owned());
        }
        Placed {
            resolution,
            served: Some(served),
            credential: None,
        }
    }

    /// `base` placed on `provider`, scoped under its path, with its model name mapped through the provider's tier mapping. Only the head is read; the rest, a whole conversation for a compaction or a subagent, streams through unread.
    async fn to_provider(&self, base: RoutedRequest, provider: &str) -> Placed {
        // Any other request on a Messages sub-resource (a batch, its results, a listing) carries no model to map and is placed with its body untouched.
        let carries_model = is_messages_request(&base.method, extract_pathname(&base.url));
        let (requested, base) = if carries_model {
            let scan = scan_request_head(base, false, None, None).await;
            (scan.model.clone(), scan.replayed)
        } else {
            (None, base)
        };
        let mapping = (self.deps.provider_mapping)(
            provider,
            base.session.session_id.as_deref(),
            requested.as_deref().unwrap_or_default(),
        );
        let (choice, credential) = match mapping {
            Ok(mapping) => mapping,
            Err(error) => {
                abandon_body(base.body);
                return Placed::refused(self.fault(&error));
            }
        };
        let (mut scoped, served) = match choice {
            MappedModel::Refused(message) => {
                abandon_body(base.body);
                return Placed::refused(refusal(400, message));
            }
            MappedModel::Mapped(model) if requested.is_some() => {
                match Self::head_to_rewrite(base).await {
                    Ok(scan) => (Self::rewritten(scan, &model), Some(model)),
                    Err(refused) => return Placed::refused(refused),
                }
            }
            MappedModel::Mapped(model) => (base, Some(model)),
            MappedModel::AsIs => (base, requested.clone()),
        };
        scoped.url = format!(
            "{PROVIDER_PATH_PREFIX}{}{}",
            pct_encode_component(provider),
            scoped.url
        );
        scoped.door_scoped = true;
        let mut resolution = (self.resolve)(scoped).await;
        if let RouteResolution::Ok(resolved) = &mut resolution {
            // The pipeline would otherwise serve the request it received, which names no provider.
            if resolved.request.is_none() {
                return Placed::refused(served_unsaid());
            }
            if requested.is_some() {
                resolved.requested_model.clone_from(&requested);
            }
        }
        Placed {
            resolution,
            served,
            credential,
        }
    }

    fn arrival_of(&self, request: &RoutedRequest) -> Result<Option<Arrival>, LocalStateFault> {
        let Some(launch) = request.session.launch else {
            return Ok(None);
        };
        if request.session.provider.is_some()
            || !is_messages_inference_path(extract_pathname(&request.url))
        {
            return Ok(None);
        }
        Ok(Some(Arrival {
            launch,
            ticket: self.deps.record.begin(launch),
            current: self.deps.record.route_of(launch)?,
        }))
    }

    /// The request with its model renamed, or as it came when nothing renames it.
    async fn renamed(
        &self,
        request: RoutedRequest,
        arrival: Option<&Arrival>,
    ) -> Result<Renamed, RouteResolution> {
        let as_it_came = |request| Renamed {
            request,
            asked: None,
            overridden: false,
            own_login: None,
        };
        if !is_messages_request(&request.method, extract_pathname(&request.url))
            || declared_length(&request.headers)
                .is_some_and(|length| length > self.deps.body_limit_bytes)
        {
            return Ok(as_it_came(request));
        }
        let found = scan_request_head(request, false, None, None).await;
        let request = found.replayed;
        let Some(asked) = found.model else {
            return Ok(as_it_came(request));
        };
        let launch = request.session.launch;
        if let Some(launch) = launch {
            self.deps.record.note_claude_name(launch, &asked);
        }
        let main = is_main(&request);
        let renamed = {
            let unread = RefCell::new(None);
            let route_provider = || {
                let looked_up;
                let context = match arrival {
                    Some(arrival) => arrival.current.as_ref(),
                    None => {
                        looked_up = launch.and_then(|launch| {
                            self.deps.record.route_of(launch).unwrap_or_else(|fault| {
                                unread.replace(Some(fault));
                                None
                            })
                        });
                        looked_up.as_ref()
                    }
                };
                session_route_provider(request.session.provider.as_deref(), context)
            };
            let outcome = (self.deps.rename)(&asked, &request, main, &route_provider);
            match unread.take() {
                Some(fault) => Err(fault),
                None => outcome,
            }
        };
        match renamed {
            Err(error) => {
                abandon_body(request.body);
                Err(self.fault(&error))
            }
            Ok(RenameOutcome::Refusal(message)) => {
                abandon_body(request.body);
                Err(refusal(400, message))
            }
            Ok(RenameOutcome::Unchanged) => Ok(as_it_came(request)),
            Ok(RenameOutcome::Renamed {
                name,
                overridden,
                on_anthropic,
            }) => {
                let scan = Self::head_to_rewrite(request).await?;
                Ok(Renamed {
                    request: Self::rewritten(scan, &name),
                    asked: Some(asked),
                    overridden,
                    own_login: on_anthropic.then_some(name),
                })
            }
        }
    }

    /// Whether `model` chooses the Anthropic route by name.
    fn chooses_anthropic(&self, model: Option<&str>) -> Result<bool, LocalStateFault> {
        Ok(
            model.is_some_and(|model| model.starts_with(ANTHROPIC_PREFIX))
                && !(self.deps.defines_provider)(ANTHROPIC_ROUTE_NAME)?,
        )
    }

    /// A helper is placed by the context before anything resolves it.
    async fn helper(
        &self,
        request: RoutedRequest,
        current: Option<&RouteContext>,
        own_login: Option<&str>,
    ) -> RouteResolution {
        let (model, request) =
            if is_messages_request(&request.method, extract_pathname(&request.url)) {
                let scan = scan_request_head(request, false, None, None).await;
                (scan.model, scan.replayed)
            } else {
                (None, request)
            };
        if let Some(name) = own_login {
            return self.to_anthropic(request, name).await.resolution;
        }
        match self.chooses_anthropic(model.as_deref()) {
            Err(error) => {
                abandon_body(request.body);
                return self.fault(&error);
            }
            Ok(true) => {
                return self
                    .to_anthropic(request, model.as_deref().unwrap_or_default())
                    .await
                    .resolution;
            }
            Ok(false) => {}
        }
        match current.and_then(provider_of) {
            Some(provider) => self.to_provider(request, &provider).await.resolution,
            None => (self.resolve)(request).await,
        }
    }

    async fn routed(&self, renamed: Renamed, arrival: Option<Arrival>) -> RouteResolution {
        let Renamed {
            request,
            asked,
            overridden,
            own_login,
        } = renamed;
        let Some(arrival) = arrival else {
            return match own_login {
                Some(name) => self.to_anthropic(request, &name).await.resolution,
                None => (self.resolve)(request).await,
            };
        };
        let current = arrival.current.clone();
        if !is_main(&request) {
            return self
                .helper(request, current.as_ref(), own_login.as_deref())
                .await;
        }
        let login = login_of(&request.session);
        let session_id = request.session.session_id.clone();
        let is_turn = is_messages_request(&request.method, extract_pathname(&request.url));
        let url = request.url.clone();
        let overridden_from = || overridden.then(|| current.clone());
        let anthropic = |requested: Option<String>| ContextFacts {
            kind: LaunchRouteKind::Anthropic,
            credential: Some(login.clone()),
            requested,
            overridden_from: overridden_from(),
        };
        // A name the door placed on the session's own login goes there before the resolver sees it, which would give `anthropic/<model>` to a provider file called `anthropic`.
        if let Some(name) = own_login {
            let placed = self.to_anthropic(request, &name).await;
            if let RouteResolution::Ok(resolved) = &placed.resolution {
                let requested = asked.or(Some(name));
                self.record_serving(
                    &arrival,
                    resolved,
                    anthropic(requested),
                    placed.served.as_deref(),
                );
            }
            return placed.resolution;
        }
        let mut resolved = match (self.resolve)(request).await {
            RouteResolution::Ok(resolved) => resolved,
            refused @ RouteResolution::Err { .. } => return refused,
        };
        let requested = resolved.requested_model.clone();
        // The context records the name the session asked for, whatever it was renamed to.
        let recorded_as = asked.or_else(|| requested.clone());
        let served_url = resolved.request.as_ref().map_or(&url, |served| &served.url);
        let served = parse_provider_path(extract_pathname(served_url)).map(|(name, _)| name);
        if served.is_none() {
            // The resolver left the request on the Anthropic route, which one that chose it by name is entitled to. Any other goes where the context says and never to the launch's account, whatever it names.
            let chose = match self.chooses_anthropic(requested.as_deref()) {
                Ok(chose) => chose,
                Err(error) => return self.fault(&error),
            };
            let bare_claude = requested.as_deref().is_some_and(is_bare_claude_name);
            // A context an override made lasts only while an override applies: a bare Claude name none covers now goes back to the route the session itself chose.
            let lapsed = !overridden
                && bare_claude
                && current
                    .as_ref()
                    .is_some_and(|context| context.moved_by_override);
            let (provider, goes_back) = if lapsed {
                let chosen = current
                    .as_ref()
                    .and_then(|context| context.chosen_provider.clone());
                (chosen, true)
            } else {
                (current.as_ref().and_then(provider_of), false)
            };
            if chose || provider.is_some() {
                let Some(base) = resolved.request.take() else {
                    return served_unsaid();
                };
                if chose {
                    let placed = self
                        .to_anthropic(base, requested.as_deref().unwrap_or_default())
                        .await;
                    if let RouteResolution::Ok(resolved) = &placed.resolution {
                        self.record_serving(
                            &arrival,
                            resolved,
                            anthropic(recorded_as),
                            placed.served.as_deref(),
                        );
                    }
                    return placed.resolution;
                }
                let provider = provider.unwrap_or_default();
                let placed = self.to_provider(base, &provider).await;
                // A request that chose no route moves nothing: only a Claude name or `auto` is a fact about the main loop worth recording.
                if let RouteResolution::Ok(resolved) = &placed.resolution
                    && (bare_claude || requested.as_deref() == Some(AUTO_MODEL))
                {
                    let still_overridden = !goes_back
                        && current
                            .as_ref()
                            .is_some_and(|context| context.moved_by_override);
                    let facts = ContextFacts {
                        kind: LaunchRouteKind::Provider { provider },
                        credential: placed.credential,
                        requested: recorded_as,
                        overridden_from: still_overridden.then(|| current.clone()),
                    };
                    let served = unless_auto(placed.served);
                    self.record_serving(&arrival, resolved, facts, served.as_deref());
                }
                return placed.resolution;
            }
        }
        // Any other request (a batch, its results, a listing) is a fact about no turn, so it leaves the context as it was.
        if !is_turn {
            return RouteResolution::Ok(resolved);
        }
        let (facts, served_model) = match served {
            None => (
                anthropic(recorded_as),
                resolved.served_model.clone().or(requested),
            ),
            Some(provider) => {
                let credential =
                    match (self.deps.provider_mapping)(&provider, session_id.as_deref(), "") {
                        Ok((_, credential)) => credential,
                        Err(error) => return self.fault(&error),
                    };
                let facts = ContextFacts {
                    kind: LaunchRouteKind::Provider { provider },
                    credential,
                    requested: recorded_as,
                    overridden_from: overridden_from(),
                };
                (facts, unless_auto(resolved.served_model.clone()))
            }
        };
        self.record_serving(&arrival, &resolved, facts, served_model.as_deref());
        RouteResolution::Ok(resolved)
    }

    async fn route(&self, request: RoutedRequest) -> RouteResolution {
        let arrival = match self.arrival_of(&request) {
            Ok(arrival) => arrival,
            Err(error) => {
                abandon_body(request.body);
                return self.fault(&error);
            }
        };
        let renamed = match self.renamed(request, arrival.as_ref()).await {
            Ok(renamed) => renamed,
            Err(refused) => return refused,
        };
        let asked = renamed.asked.clone();
        let mut resolution = self.routed(renamed, arrival).await;
        // The usage log records the name the request asked for, as the context does.
        if let RouteResolution::Ok(resolved) = &mut resolution
            && asked.is_some()
        {
            resolved.requested_model = asked;
        }
        resolution
    }
}

fn served_unsaid() -> RouteResolution {
    refusal(
        500,
        "the provider resolver served a request without saying which request it served",
    )
}

/// Whether the request is a turn of the main loop: class `main`, or no class at all, and no agent id.
fn is_main(request: &RoutedRequest) -> bool {
    request_class_of(&request.headers).is_none_or(|class| class == MAIN_REQUEST_CLASS)
}

/// Wraps `resolve` so each request of a session launched on no provider goes where its main loop's context says, and keeps the context current. A session launched on a provider carries it on every request and routes exactly as `resolve` does.
#[must_use]
pub fn following_main_loop(resolve: ResolveRouteFn, deps: MainLoopRoutingDeps) -> ResolveRouteFn {
    let following = Arc::new(Following { resolve, deps });
    Arc::new(move |request| {
        let following = Arc::clone(&following);
        let routed: Pin<Box<dyn Future<Output = RouteResolution> + Send>> =
            Box::pin(async move { following.route(request).await });
        routed
    })
}

#[cfg(test)]
mod tests;
