use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

use crate::{
    boundary::{
        CancellationToken, ErrorKind, Result, ResultStream,
        event::{
            AdmittedSocketEvent, ConnectionKey, ConnectionRegistry, DELIVERY_FENCE, DeliveryFence,
            Event, PublicationTurn, SettleSubscription, SocketOrder,
        },
    },
    session::{api::SessionListChange, http::replay::Cut},
};

use super::{
    error,
    live::{Delivery, Filter, Publication, SocketFilter},
};

const INLINE_CLONE_BYTES: usize = 256 * 1024;

pub(super) fn inline_clone(event: &Event) -> bool {
    use serde_json::Value;
    let mut bytes = INLINE_CLONE_BYTES;
    let mut visits = 128usize;
    fn spend(left: &mut usize, amount: usize) -> bool {
        match left.checked_sub(amount) {
            Some(rest) => {
                *left = rest;
                true
            }
            None => false,
        }
    }
    fn fields(fields: &crate::boundary::Document, left: &mut usize, visits: &mut usize) -> bool {
        fields
            .iter()
            .all(|(key, value)| spend(left, 48 + key.capacity()) && fits(value, left, visits))
    }
    fn fits(value: &Value, left: &mut usize, visits: &mut usize) -> bool {
        spend(visits, 1)
            && match value {
                Value::String(text) => spend(left, text.capacity()),
                Value::Array(values) => {
                    spend(
                        left,
                        values
                            .capacity()
                            .saturating_mul(std::mem::size_of::<Value>()),
                    ) && values.iter().all(|value| fits(value, left, visits))
                }
                Value::Object(values) => fields(values, left, visits),
                _ => true,
            }
    }
    spend(
        &mut bytes,
        128 + event.kind.capacity()
            + event.request_id.capacity()
            + event.session_id.as_ref().map_or(0, String::capacity)
            + event.uuid.as_ref().map_or(0, String::capacity),
    ) && fields(&event.fields, &mut bytes, &mut visits)
}

pub(super) trait Queued: Clone + Send + Sync + 'static {
    type Output: Send;

    fn needs_offload(&self, _shared: bool) -> bool {
        false
    }

    fn into_output(self) -> Self::Output;

    fn live_matches(&self, _eligibility: &ReplayEligibility) -> bool {
        true
    }

    fn private_marker(&self, _route: &Route<Self>) -> bool {
        false
    }

    fn observe_replay(&self, _eligibility: &mut ReplayEligibility) -> Option<ReplayUpdate> {
        None
    }
}

impl Queued for Publication {
    type Output = Delivery;

    fn needs_offload(&self, shared: bool) -> bool {
        match self {
            Self::Event(event, inline) | Self::Fenced(event, inline, _) => {
                !*inline && (shared || Arc::strong_count(event) > 1)
            }
            Self::Refresh(_) => false,
        }
    }

    fn live_matches(&self, eligibility: &ReplayEligibility) -> bool {
        let Some((event, _)) = self.event() else {
            return true;
        };
        let state = eligibility.current.state.lock().unwrap();
        match &*state {
            Ok(rules) => {
                !rules
                    .facts
                    .contains(event.uuid.as_deref().unwrap_or_default())
                    && !rules
                        .cut
                        .as_ref()
                        .is_some_and(|cut| cut.clone().observe(event))
                    && !(eligibility.current.private_assistant && event.kind == "assistant_turn")
            }
            Err(_) => true,
        }
    }

    fn private_marker(&self, route: &Route<Self>) -> bool {
        route.eligibility.current.private_assistant && self.kind() == "assistant_turn"
    }

    fn observe_replay(&self, eligibility: &mut ReplayEligibility) -> Option<ReplayUpdate> {
        if replay_refresh(self) {
            return Some(eligibility.refresh());
        }
        if let Some((event, _)) = self.event() {
            eligibility.observe_raw(event);
        }
        None
    }

    fn into_output(self) -> Delivery {
        match self {
            Self::Event(event, _) => Delivery::Event(Arc::unwrap_or_clone(event)),
            Self::Fenced(event, _, marker) => {
                let mut event = Arc::unwrap_or_clone(event);
                event
                    .fields
                    .insert(DELIVERY_FENCE.into(), marker.to_string().into());
                Delivery::Event(event)
            }
            Self::Refresh(refresh) => Delivery::Refresh(refresh),
        }
    }
}

impl Queued for SessionListChange {
    type Output = Self;

    fn into_output(self) -> Self {
        self
    }
}

pub(super) async fn clone_event(event: Arc<Event>) -> Result<Event> {
    match Arc::try_unwrap(event) {
        Ok(event) => Ok(event),
        Err(event) if inline_clone(&event) => Ok(Arc::unwrap_or_clone(event)),
        Err(event) => copy(move || Arc::unwrap_or_clone(event)).await,
    }
}

async fn copy<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    super::projection::settle(move || Ok(work()))
        .await
        .map_err(|mut err| {
            err.detail = format!("session event copy failed: {}", err.detail);
            err
        })
}

async fn take_item<T: Queued>(
    value: Arc<T>,
    #[cfg(test)] copy_gate: &Mutex<Option<super::tests::BlockingGate>>,
) -> Result<T::Output> {
    if value.needs_offload(Arc::strong_count(&value) > 1) {
        #[cfg(test)]
        let gate = copy_gate.lock().unwrap().take();
        return copy(move || {
            #[cfg(test)]
            if let Some(gate) = gate {
                gate.wait();
            }
            Arc::unwrap_or_clone(value).into_output()
        })
        .await;
    }
    Ok(Arc::unwrap_or_clone(value).into_output())
}

pub(super) struct Route<T> {
    key: ConnectionKey,
    order: Arc<SocketOrder>,
    registry: Arc<dyn ConnectionRegistry>,
    active: bool,
    binding_order: Option<u64>,
    binding_cancel: Option<CancellationToken>,
    handoff: Option<Arc<ReplayHandoff<T>>>,
    staged: Vec<Weak<Staged<T>>>,
    eligibility: ReplayEligibility,
}

impl<T> Route<T> {
    pub(super) fn new(
        key: ConnectionKey,
        order: Arc<SocketOrder>,
        registry: Arc<dyn ConnectionRegistry>,
    ) -> Self {
        let binding = crate::session::http::SOCKET_REBIND
            .try_with(|cut| *cut)
            .ok();
        let handoff = binding
            .filter(|(_, replay, _)| *replay)
            .map(|_| Arc::new(ReplayHandoff::default()));
        Self {
            key,
            order,
            registry,
            active: false,
            binding_order: binding.map(|(order, _, _)| order),
            binding_cancel: None,
            handoff,
            staged: Vec::new(),
            eligibility: ReplayEligibility::capture(
                None,
                false,
                binding.is_some_and(|(_, _, private)| private),
            ),
        }
    }

    fn target(&self, cancel: &CancellationToken) -> RefreshRecipient {
        RefreshRecipient {
            registry: self.registry.clone(),
            key: self.key.clone(),
            cancel: cancel.clone(),
        }
    }

    fn activate(&mut self, eligibility: ReplayEligibility) {
        self.eligibility = eligibility;
        self.active = true;
        self.binding_cancel = None;
    }
}

type Ordered<T> = (PublicationTurn, SelectedPayload<T>);

struct ReplayHandoff<T> {
    prefix: Mutex<Option<PublicationTurn>>,
    held: Mutex<Vec<SharedPublication<T>>>,
}

impl<T> Default for ReplayHandoff<T> {
    fn default() -> Self {
        Self {
            prefix: Mutex::default(),
            held: Mutex::default(),
        }
    }
}

type SharedPublication<T> = Arc<Mutex<Option<HeldPublication<T>>>>;

struct HeldPublication<T> {
    selected: Ordered<T>,
    restore: oneshot::Sender<Option<Ordered<T>>>,
}

impl<T> Drop for ReplayHandoff<T> {
    fn drop(&mut self) {
        for held in self.held.get_mut().unwrap().drain(..) {
            if let Some(held) = held.lock().unwrap().take() {
                let _ = held.restore.send(Some(held.selected));
            }
        }
    }
}

struct Staged<T> {
    claimed: Arc<AtomicBool>,
    value: Mutex<Option<Arc<T>>>,
    admitted: Mutex<Option<Ordered<T>>>,
    shared: Option<SharedPublication<T>>,
}

enum Selection<T> {
    Internal,
    Active(PublicationTurn),
    Held(oneshot::Receiver<Option<Ordered<T>>>),
    Staged(Arc<Staged<T>>),
}

type Admission = oneshot::Receiver<Result<Option<AdmittedSocketEvent>>>;

struct SelectedPayload<T> {
    value: Arc<T>,
    admission: Option<Admission>,
    refresh: Option<ReplayUpdate>,
    transferable: bool,
}

impl<T> From<Arc<T>> for SelectedPayload<T> {
    fn from(value: Arc<T>) -> Self {
        Self {
            value,
            admission: None,
            refresh: None,
            transferable: false,
        }
    }
}

struct Selected<T> {
    payload: Option<SelectedPayload<T>>,
    route: Selection<T>,
}

#[derive(Default)]
struct ReplayRules {
    facts: HashSet<String>,
    cut: Option<Cut>,
}

impl ReplayRules {
    fn capture(sync: Option<&Event>, replay: bool) -> Self {
        let Some(sync) = sync else {
            return Self::default();
        };
        Self {
            facts: super::projection::replayed_facts(sync),
            cut: replay.then(|| Cut::capture(sync)),
        }
    }

    fn filters(&mut self, event: &Event, private_assistant: bool) -> bool {
        event
            .uuid
            .as_ref()
            .is_some_and(|id| self.facts.contains(id))
            || self.cut.as_mut().is_some_and(|cut| cut.observe(event))
            || private_assistant && event.kind == "assistant_turn"
    }
}

type ReplayState = std::result::Result<ReplayRules, Vec<ReplayObservation>>;

enum ReplayObservation {
    Metadata(Arc<Publication>),
    Selected(Arc<Publication>, LiveAdmissions),
}

#[derive(Clone)]
pub(super) struct ReplayUpdate {
    state: Arc<Mutex<ReplayState>>,
    replay: bool,
    private_assistant: bool,
    recipient: Option<RefreshRecipient>,
    previous: Option<Arc<Mutex<ReplayState>>>,
}

#[derive(Clone)]
struct RefreshRecipient {
    registry: Arc<dyn ConnectionRegistry>,
    key: ConnectionKey,
    cancel: CancellationToken,
}

impl ReplayUpdate {
    pub(super) fn settle(&self, event: &Event) -> Result<Option<AdmittedSocketEvent>> {
        let admitted = if let Some(recipient) = &self.recipient {
            recipient
                .registry
                .admit_live_event(
                    event,
                    None,
                    &[(recipient.key.clone(), recipient.cancel.clone())],
                )?
                .pop()
                .flatten()
        } else {
            None
        };
        self.resolve(ReplayRules::capture(Some(event), self.replay));
        Ok(admitted)
    }

    pub(super) fn skip(self) {
        let rules = {
            let previous = self.previous.as_ref().expect("refresh has a predecessor");
            let mut previous = previous.lock().unwrap();
            let Ok(rules) = &mut *previous else {
                unreachable!("the preceding replay cut was resolved");
            };
            std::mem::take(rules)
        };
        self.resolve(rules);
    }

    fn resolve(&self, mut rules: ReplayRules) {
        let mut work = Vec::new();
        {
            let mut state = self.state.lock().unwrap();
            let Err(observations) = std::mem::replace(&mut *state, Ok(ReplayRules::default()))
            else {
                unreachable!("one materialization per subscription refresh");
            };
            for observation in observations {
                match observation {
                    ReplayObservation::Metadata(raw) => {
                        rules.filters(raw.event().unwrap().0, self.private_assistant);
                    }
                    ReplayObservation::Selected(raw, pending) => {
                        if rules.filters(raw.event().unwrap().0, self.private_assistant) {
                            pending.suppress();
                        } else if let Some(settle) = pending.into_work(raw) {
                            work.push(settle);
                        }
                    }
                }
            }
            *state = Ok(rules);
        }
        for settle in work {
            settle();
        }
    }
}

pub(super) struct ReplayEligibility {
    current: ReplayUpdate,
}

impl Default for ReplayEligibility {
    fn default() -> Self {
        Self::capture(None, false, false)
    }
}

impl ReplayEligibility {
    pub(super) fn capture(sync: Option<&Event>, replay: bool, private_assistant: bool) -> Self {
        Self {
            current: ReplayUpdate {
                state: Arc::new(Mutex::new(Ok(ReplayRules::capture(sync, replay)))),
                replay,
                private_assistant,
                recipient: None,
                previous: None,
            },
        }
    }

    fn refresh(&mut self) -> ReplayUpdate {
        let previous = std::mem::replace(
            &mut self.current.state,
            Arc::new(Mutex::new(Err(Vec::new()))),
        );
        ReplayUpdate {
            previous: Some(previous),
            ..self.current.clone()
        }
    }

    fn observe_raw(&mut self, event: &Event) {
        if !replay_transition(event) {
            return;
        }
        match &mut *self.current.state.lock().unwrap() {
            Ok(rules) => {
                rules.filters(event, self.current.private_assistant);
            }
            Err(observations) => {
                observations.push(ReplayObservation::Metadata(event_marker(event)))
            }
        }
    }
}

fn replay_refresh(value: &Publication) -> bool {
    matches!(value.kind(), "sync_session" | "session_history_refreshed")
}

fn replay_transition(event: &Event) -> bool {
    matches!(
        event.kind.as_str(),
        "assistant_turn"
            | "tool_result_turn"
            | "turn_started"
            | "user_message_committed"
            | "turn_result"
            | "done"
            | "interrupted"
    )
}

fn event_marker(event: &Event) -> Arc<Publication> {
    let fields = ["ts", "tool_use_id"]
        .into_iter()
        .filter_map(|key| {
            event
                .fields
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(|value| (key.into(), value.into()))
        })
        .collect();
    Arc::new(Publication::measure(Event {
        kind: event.kind.clone(),
        session_id: event.session_id.clone(),
        request_id: event.request_id.clone(),
        created_at: event.created_at,
        uuid: event.uuid.clone(),
        fields,
    }))
}

type SelectedStream<T> = ResultStream<(
    T,
    Option<PublicationTurn>,
    Option<AdmittedSocketEvent>,
    Option<ReplayUpdate>,
)>;

struct Subscriber<T, F> {
    filter: F,
    sender: mpsc::UnboundedSender<Selected<T>>,
    route: Option<Route<T>>,
    cancel: CancellationToken,
    failure: Arc<OnceLock<(ErrorKind, String)>>,
}

type Subscribers<T, F> = Mutex<HashMap<uuid::Uuid, Subscriber<T, F>>>;

pub(super) struct Hub<T, F> {
    members: Arc<Subscribers<T, F>>,
    #[cfg(test)]
    pub(super) copy_gate: Arc<Mutex<Option<super::tests::BlockingGate>>>,
    closed: AtomicBool,
    list_reset: OnceLock<Arc<Mutex<CancellationToken>>>,
}

impl<T, F> Default for Hub<T, F> {
    fn default() -> Self {
        Self {
            members: Arc::default(),
            #[cfg(test)]
            copy_gate: Arc::default(),
            closed: AtomicBool::default(),
            list_reset: OnceLock::new(),
        }
    }
}

struct Registration<T, F> {
    id: uuid::Uuid,
    members: Weak<Subscribers<T, F>>,
}

impl<T, F> Drop for Registration<T, F> {
    fn drop(&mut self) {
        if let Some(members) = self.members.upgrade() {
            members.lock().unwrap().remove(&self.id);
        }
    }
}

impl<T: Queued, F: Send + 'static> Hub<T, F> {
    pub(super) fn subscribe(
        &self,
        filter: F,
        cancel: CancellationToken,
    ) -> Result<ResultStream<T::Output>> {
        Ok(Box::pin(
            self.subscribe_selected(filter, cancel, None)?
                .map(|item| item.map(|(value, _, _, _)| value)),
        ))
    }

    pub(super) fn subscribe_selected(
        &self,
        filter: F,
        cancel: CancellationToken,
        mut route: Option<Route<T>>,
    ) -> Result<SelectedStream<T::Output>> {
        let mut members = self.members.lock().unwrap();
        if self.closed.load(Ordering::Relaxed) {
            return Err(error(
                ErrorKind::Unavailable,
                "session subscription source closed",
            ));
        }
        if let Some(route) = &mut route {
            let competes = |previous: &Route<T>| {
                !previous.active
                    && previous.key == route.key
                    && (previous.handoff.is_some() || route.handoff.is_some())
            };
            if members.values().any(|member| {
                !member.cancel.is_cancelled()
                    && member.route.as_ref().is_some_and(|previous| {
                        competes(previous) && previous.binding_order > route.binding_order
                    })
            }) {
                return Err(error(
                    ErrorKind::Conflict,
                    "session subscription superseded",
                ));
            }
            members.retain(|_, previous| {
                if let Some(previous_route) =
                    previous.route.as_ref().filter(|route| competes(route))
                {
                    if let Some(request) = &previous_route.binding_cancel {
                        request.cancel();
                    }
                    previous.cancel.cancel();
                    return false;
                }
                true
            });
            route.binding_cancel = Some(cancel.clone());
        }
        let cancel = cancel.child_token();
        let lifetime = cancel.clone().drop_guard();
        let id = uuid::Uuid::new_v4();
        let registration = Registration {
            id,
            members: Arc::downgrade(&self.members),
        };
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let failure = Arc::new(OnceLock::new());
        members.insert(
            id,
            Subscriber {
                filter,
                sender,
                route,
                cancel: cancel.clone(),
                failure: failure.clone(),
            },
        );
        #[cfg(test)]
        let copy_gate = self.copy_gate.clone();
        Ok(Box::pin(async_stream::stream! {
            let _lifetime = lifetime;
            loop {
                if failure.get().is_some() { break; }
                let item = tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    item = receiver.recv() => item,
                };
                if failure.get().is_some() { break; }
                let Some(Selected { payload, route }) = item else { break; };
                let (payload, turn) = match route {
                    Selection::Internal => (payload.unwrap(), None),
                    Selection::Active(turn) => (payload.unwrap(), Some(turn)),
                    Selection::Held(wait) => {
                        let selected = tokio::select! {
                            biased;
                            () = cancel.cancelled() => break,
                            selected = wait => selected.ok().flatten(),
                        };
                        let Some((turn, payload)) = selected else { continue; };
                        (payload, Some(turn))
                    }
                    Selection::Staged(staged) => {
                        let Some((turn, payload)) = staged.admitted.lock().unwrap().take() else { continue; };
                        (payload, Some(turn))
                    }
                };
                let SelectedPayload { value, admission, refresh, .. } = payload;
                let admitted = if let Some(admission) = admission {
                    let result = tokio::select! {
                        biased;
                        () = cancel.cancelled() => break,
                        result = admission => result,
                    };
                    match result {
                        Ok(Ok(Some(admitted))) => Some(admitted),
                        Ok(Ok(None)) => continue,
                        Ok(Err(error)) => { yield Err(error); break; }
                        Err(_) => { yield Err(error(ErrorKind::Unavailable, "live publication admission stopped")); break; }
                    }
                } else {
                    None
                };
                let value = tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    value = take_item(value, #[cfg(test)] &copy_gate) => value,
                };
                if failure.get().is_some() { break; }
                yield value.map(|value| (value, turn, admitted, refresh));
            }
            drop(registration);
            drop(receiver);
            if let Some((kind, detail)) = failure.get() {
                yield Err(error(*kind, detail.clone()));
            }
        }))
    }

    pub(super) fn has_subscribers(&self) -> bool {
        self.has_recipient(|_| true)
    }

    pub(super) fn has_recipient(&self, accepts: impl Fn(&F) -> bool) -> bool {
        self.members
            .lock()
            .unwrap()
            .values()
            .any(|member| !member.cancel.is_cancelled() && accepts(&member.filter))
    }

    pub(super) fn publish(&self, value: T, accepts: impl Fn(&F) -> bool) {
        self.publish_group([value], |filter, _| accepts(filter));
    }

    pub(super) fn publish_group<const N: usize>(
        &self,
        values: [T; N],
        accepts: impl Fn(&F, &T) -> bool,
    ) {
        let mut members = self.members.lock().unwrap();
        for value in values.map(Arc::new) {
            Self::dispatch(
                &mut members,
                &|filter| accepts(filter, &value),
                &value,
                |member, selection| {
                    let mut payload = SelectedPayload::from(value.clone());
                    if matches!(selection, Selection::Active(_) | Selection::Held(..)) {
                        let route = member.route.as_mut().unwrap();
                        payload.refresh =
                            value
                                .observe_replay(&mut route.eligibility)
                                .map(|mut refresh| {
                                    refresh.recipient = Some(route.target(&member.cancel));
                                    refresh
                                });
                    }
                    payload
                },
            );
        }
    }

    fn dispatch(
        members: &mut HashMap<uuid::Uuid, Subscriber<T, F>>,
        accepts: &impl Fn(&F) -> bool,
        value: &T,
        mut payload: impl FnMut(&mut Subscriber<T, F>, &Selection<T>) -> SelectedPayload<T>,
    ) {
        members.retain(|_, member| !member.cancel.is_cancelled() && !member.sender.is_closed());
        let active: HashMap<_, _> = members
            .values()
            .filter_map(|member| {
                let route = member.route.as_ref()?;
                (route.active && accepts(&member.filter))
                    .then(|| (route.key.clone(), value.live_matches(&route.eligibility)))
            })
            .collect();
        let handoffs: HashMap<_, _> = members
            .values()
            .filter_map(|member| {
                let route = member.route.as_ref()?;
                let handoff = route.handoff.as_ref()?;
                if !matches!(active.get(&route.key), Some(true))
                    || !accepts(&member.filter)
                    || value.private_marker(route)
                {
                    return None;
                }
                Some((
                    route.key.clone(),
                    (handoff.clone(), Arc::new(Mutex::new(None))),
                ))
            })
            .collect();
        let mut claims = HashMap::<_, Arc<AtomicBool>>::new();
        members.retain(|_, member| {
            if !accepts(&member.filter) {
                return true;
            }
            let route = match member.route.as_mut() {
                None => Selection::Internal,
                Some(route) if route.active => {
                    if let Some((handoff, shared)) = handoffs.get(&route.key) {
                        // The prefix gets a place only when a publication already owns this socket.
                        handoff
                            .prefix
                            .lock()
                            .unwrap()
                            .get_or_insert_with(|| route.order.reserve());
                        let turn = route.order.reserve();
                        let (restore, wait) = oneshot::channel();
                        let selection = Selection::Held(wait);
                        let payload = payload(member, &selection);
                        *shared.lock().unwrap() = Some(HeldPublication {
                            selected: (turn, payload),
                            restore,
                        });
                        handoff.held.lock().unwrap().push(shared.clone());
                        return member
                            .sender
                            .send(Selected {
                                payload: None,
                                route: selection,
                            })
                            .is_ok();
                    }
                    Selection::Active(route.order.reserve())
                }
                Some(route) if route.handoff.is_none() && active.contains_key(&route.key) => {
                    return true;
                }
                Some(route) => {
                    let claimed = claims.entry(route.key.clone()).or_default().clone();
                    let staged = Arc::new(Staged {
                        claimed,
                        value: Mutex::new(None),
                        admitted: Mutex::new(None),
                        shared: handoffs.get(&route.key).map(|(_, shared)| shared.clone()),
                    });
                    route.staged.push(Arc::downgrade(&staged));
                    Selection::Staged(staged)
                }
            };
            let payload = payload(member, &route);
            let payload = if let Selection::Staged(staged) = &route {
                *staged.value.lock().unwrap() = Some(payload.value);
                None
            } else {
                Some(payload)
            };
            member.sender.send(Selected { payload, route }).is_ok()
        });
    }

    pub(super) fn fail(&self, kind: ErrorKind, detail: &str) {
        self.fail_matching(kind, detail, |_| true);
    }

    fn fail_matching(&self, kind: ErrorKind, detail: &str, accepts: impl Fn(&F) -> bool) {
        self.members.lock().unwrap().retain(|_, member| {
            if accepts(&member.filter) {
                let _ = member.failure.set((kind, detail.into()));
                member.cancel.cancel();
                false
            } else {
                true
            }
        });
    }

    pub(super) fn finish(&self) {
        let mut members = self.members.lock().unwrap();
        self.closed.store(true, Ordering::Relaxed);
        members.clear();
    }

    pub(super) fn close(&self) {
        let mut members = self.members.lock().unwrap();
        self.closed.store(true, Ordering::Relaxed);
        for (_, member) in members.drain() {
            member.cancel.cancel();
        }
    }
}

impl Hub<Publication, Filter> {
    pub(super) fn select_live(
        &self,
        raw: &Arc<Publication>,
        accepts: impl Fn(&Filter) -> bool,
    ) -> LiveAdmissions {
        let mut pending = LiveAdmissions::default();
        Self::dispatch(
            &mut self.members.lock().unwrap(),
            &accepts,
            raw.as_ref(),
            |member, selection| match selection {
                Selection::Active(_) => {
                    pending.prepare(member.route.as_mut().unwrap(), &member.cancel, raw, false)
                }
                Selection::Held(_) => {
                    pending.prepare(member.route.as_mut().unwrap(), &member.cancel, raw, true)
                }
                _ => raw.clone().into(),
            },
        );
        pending
    }

    pub(super) fn activate_socket(
        &self,
        binding: &SocketFilter,
        eligibility: ReplayEligibility,
    ) -> (Option<PublicationTurn>, Option<SettleSubscription>) {
        let mut members = self.members.lock().unwrap();
        if !members.values().any(|member| {
            !member.cancel.is_cancelled()
                && !member.sender.is_closed()
                && member.filter.socket.as_ref().is_some_and(|socket| {
                    socket.key == binding.key && socket.binding == binding.binding
                })
        }) {
            let _ = crate::session::http::SOCKET_BIND_CANCEL.try_with(CancellationToken::cancel);
            return (None, None);
        }
        let mut activation = (None, None);
        let mut eligibility = Some(eligibility);
        members.retain(|_, member| {
            if let Some(socket) = &mut member.filter.socket
                && socket.key == binding.key
            {
                if socket.binding == binding.binding {
                    socket.active = true;
                    if let Some(route) = &mut member.route {
                        let handoff = route.handoff.take();
                        let prefix = handoff
                            .as_ref()
                            .and_then(|handoff| handoff.prefix.lock().unwrap().take())
                            .unwrap_or_else(|| route.order.reserve());
                        route.activate(eligibility.take().unwrap());
                        let mut staged: Vec<_> = std::mem::take(&mut route.staged)
                            .into_iter()
                            .filter_map(|entry| entry.upgrade())
                            .filter(|entry| !entry.claimed.swap(true, Ordering::Relaxed))
                            .map(|entry| {
                                let held = entry
                                    .shared
                                    .as_ref()
                                    .and_then(|held| held.lock().unwrap().take());
                                (entry, held, None)
                            })
                            .collect();
                        let mut next = None;
                        for (_, held, slot) in staged.iter_mut().rev() {
                            if let Some(held) = held {
                                next = Some(held.selected.0.clone());
                            }
                            *slot = next.clone();
                        }
                        let mut work = Vec::new();
                        for (staged, held, slot) in staged {
                            let raw = staged.value.lock().unwrap().take().unwrap();
                            let turn = slot.unwrap_or_else(|| route.order.reserve());
                            let mut pending = LiveAdmissions::default();
                            let carried = held.map(|held| {
                                let _ = held.restore.send(None);
                                held.selected.1
                            });
                            let payload = if let Some(payload) =
                                carried.filter(|payload| payload.transferable)
                            {
                                raw.observe_replay(&mut route.eligibility);
                                payload
                            } else {
                                pending.prepare(route, &member.cancel, &raw, false)
                            };
                            *staged.admitted.lock().unwrap() = Some((turn, payload));
                            if !pending.targets.is_empty() {
                                work.push((raw, pending));
                            }
                        }
                        let settle = (!work.is_empty()).then(|| -> SettleSubscription {
                            Box::new(move || {
                                for (raw, pending) in work {
                                    let (event, delivery) = raw.event().unwrap();
                                    let _ = pending.settle(event, delivery);
                                }
                            })
                        });
                        activation = (Some(prefix), settle);
                    }
                } else if socket.active && member.route.is_some() {
                    // Dropping only the sender lets the old feed settle already-selected work.
                    return false;
                } else {
                    socket.active = false;
                }
            }
            true
        });
        activation
    }

    pub(super) fn publish_aside(
        &self,
        mut event: Event,
        inline: bool,
        connections: Option<&dyn ConnectionRegistry>,
        accepts: impl Fn(&Filter) -> bool,
    ) -> (Result<Option<DeliveryFence>>, Option<SettleSubscription>) {
        let mut members = self.members.lock().unwrap();
        let mut recipients = Vec::new();
        let cancellations = FuturesUnordered::new();
        // Keep socket activation, receipt assignment, and ordered enqueue in one critical section.
        members.retain(|_, member| {
            if member.cancel.is_cancelled() || member.sender.is_closed() {
                return false;
            }
            if !accepts(&member.filter) {
                return true;
            }
            let fenced = member.filter.socket.as_ref().filter(|socket| socket.active);
            if let Some(socket) = fenced {
                recipients.push(socket.key.clone());
                cancellations.push(member.cancel.clone().cancelled_owned());
            }
            true
        });
        let fence = if let Some(connections) = connections.filter(|_| !recipients.is_empty()) {
            let deadline = Instant::now() + std::time::Duration::from_secs(2);
            connections.fence_delivery(&mut event, &recipients, deadline).map(|fence| {
                let mut cancellations = cancellations;
                let wait: DeliveryFence = Box::pin(async move {
                    tokio::select! {
                        biased;
                        result = fence => result,
                        _ = cancellations.next() => Err(error(ErrorKind::Unavailable, "WebSocket delivery subscription ended")),
                    }
                });
                Some(wait)
            })
        } else {
            Ok(None)
        };
        let marker = event.fields.shift_remove(DELIVERY_FENCE);
        let event = Arc::new(event);
        let marked = marker.and_then(|value| {
            value.as_str().map(|marker| {
                Arc::new(Publication::Fenced(
                    event.clone(),
                    inline,
                    Arc::from(marker),
                ))
            })
        });
        let plain = Arc::new(Publication::Event(event, inline));
        let mut pending = LiveAdmissions::default();
        Self::dispatch(
            &mut members,
            &accepts,
            plain.as_ref(),
            |member, selection| {
                let value = if member
                    .filter
                    .socket
                    .as_ref()
                    .is_some_and(|socket| socket.active)
                {
                    marked.as_ref().unwrap_or(&plain)
                } else {
                    &plain
                };
                match selection {
                    Selection::Active(_) => pending.prepare(
                        member.route.as_mut().unwrap(),
                        &member.cancel,
                        value,
                        false,
                    ),
                    Selection::Held(_) => {
                        pending.prepare(member.route.as_mut().unwrap(), &member.cancel, value, true)
                    }
                    _ => value.clone().into(),
                }
            },
        );
        let settle = (!pending.targets.is_empty()).then(|| -> SettleSubscription {
            Box::new(move || {
                let (event, delivery) = marked.as_ref().unwrap_or(&plain).event().unwrap();
                let _ = pending.settle(event, delivery);
            })
        });
        (fence, settle)
    }
}

#[derive(Default)]
pub(super) struct LiveAdmissions {
    registry: Option<Arc<dyn ConnectionRegistry>>,
    targets: Vec<(ConnectionKey, CancellationToken)>,
    replies: Vec<oneshot::Sender<Result<Option<AdmittedSocketEvent>>>>,
    marker: Option<Arc<Publication>>,
}

impl LiveAdmissions {
    pub(super) fn needs_encoding(&self) -> bool {
        !self.targets.is_empty()
    }

    pub(super) fn into_work(self, raw: Arc<Publication>) -> Option<SettleSubscription> {
        (!self.targets.is_empty()).then(|| -> SettleSubscription {
            Box::new(move || {
                let (event, delivery) = raw.event().unwrap();
                let _ = self.settle(event, delivery);
            })
        })
    }

    fn prepare(
        &mut self,
        route: &mut Route<Publication>,
        cancel: &CancellationToken,
        raw: &Arc<Publication>,
        handoff: bool,
    ) -> SelectedPayload<Publication> {
        if replay_refresh(raw) {
            let mut refresh = route.eligibility.refresh();
            refresh.recipient = Some(route.target(cancel));
            return SelectedPayload {
                value: raw.clone(),
                admission: None,
                refresh: Some(refresh),
                transferable: false,
            };
        }
        let Some((event, _)) = raw.event() else {
            return raw.clone().into();
        };
        let replay = &route.eligibility.current;
        let mut pending_state = replay.state.lock().unwrap();
        let mut transferable = true;
        let mut deferred = LiveAdmissions::default();
        if let Ok(rules) = &mut *pending_state {
            if rules.filters(event, replay.private_assistant) {
                let (send, receive): (_, Admission) = oneshot::channel();
                let _ = send.send(Ok(Some(Box::new(|| Ok(())))));
                return SelectedPayload {
                    value: event_marker(event),
                    admission: Some(receive),
                    refresh: None,
                    transferable: false,
                };
            }
        } else if event.uuid.is_some() || replay_transition(event) {
            if handoff {
                // A pending refresh can still make this publication a replay duplicate.
                if replay_transition(event)
                    && let Err(observations) = &mut *pending_state
                {
                    observations.push(ReplayObservation::Metadata(event_marker(event)));
                }
                return raw.clone().into();
            }
            transferable = false;
        }
        let prepare = if transferable { self } else { &mut deferred };
        let (send, receive) = oneshot::channel();
        prepare
            .registry
            .get_or_insert_with(|| route.registry.clone());
        // The selected physical write can survive retirement of its original logical feed.
        let cancel = if handoff {
            CancellationToken::new()
        } else {
            cancel.clone()
        };
        prepare.targets.push((route.key.clone(), cancel));
        prepare.replies.push(send);
        let value = prepare
            .marker
            .get_or_insert_with(|| event_marker(event))
            .clone();
        if let Err(observations) = &mut *pending_state
            && !deferred.targets.is_empty()
        {
            observations.push(ReplayObservation::Selected(raw.clone(), deferred));
        }
        SelectedPayload {
            value,
            admission: Some(receive),
            refresh: None,
            transferable,
        }
    }

    fn suppress(self) {
        for reply in self.replies {
            let _ = reply.send(Ok(Some(Box::new(|| Ok(())))));
        }
    }

    pub(super) fn settle(self, event: &Event, delivery: Option<&str>) -> Result<()> {
        let Some(registry) = self.registry else {
            return Ok(());
        };
        match registry.admit_live_event(event, delivery, &self.targets) {
            Ok(writes) => {
                assert_eq!(self.replies.len(), writes.len());
                for (reply, write) in self.replies.into_iter().zip(writes) {
                    let _ = reply.send(Ok(write));
                }
                Ok(())
            }
            Err(failure) => {
                tracing::warn!(%failure, "could not encode live session publication");
                for reply in self.replies {
                    let _ = reply.send(Err(error(failure.kind, &failure.detail)));
                }
                Err(failure)
            }
        }
    }
}

impl super::Sessions {
    pub(crate) fn list_reset_epoch(&self) -> Arc<Mutex<CancellationToken>> {
        self.core.list.list_reset.get_or_init(Arc::default).clone()
    }

    /// Invalidate pending list snapshots and retire established watches after a committed reload.
    pub fn reset_list_watchers(&self) {
        self.publish_list_reload(|| Ok::<_, std::convert::Infallible>(()))
            .unwrap();
    }

    /// Commit a prepared configuration and invalidate list snapshots at the same boundary.
    pub fn publish_list_reload<T, E>(
        &self,
        publish: impl FnOnce() -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        let epoch = self.list_reset_epoch();
        let mut previous = epoch.lock().unwrap();
        let result = publish()?;
        std::mem::take(&mut *previous).cancel();
        self.core
            .list
            .publish(crate::session::api::SessionListChange::Reset, |_| true);
        Ok(result)
    }
}

#[cfg(test)]
mod tests;
