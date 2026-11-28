use std::{
    collections::HashMap,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use futures::FutureExt as _;
use http_body_util::BodyExt;
use rand::RngExt as _;
use spin_factors::{RuntimeFactors, RuntimeFactorsInstanceState};
use spin_factors_executor::InstanceState;
use tokio::sync::{Notify, OwnedSemaphorePermit, RwLock, Semaphore, mpsc, oneshot};
use tracing::Instrument as _;
use wasmtime::component::Accessor;
use wasmtime_wasi_http::{
    WasiHttpCtxView,
    p2::body::HyperIncomingBody as Body,
    p3::{
        self,
        bindings::{ServiceIndices, http::types},
    },
};

use crate::TriggerApp;

const LIFECYCLE_EXPORT: &str = "spin:stateful-component/lifecycle@0.2.0";

type StoreData<F> = InstanceState<<F as RuntimeFactors>::InstanceState, ()>;
type InstanceKey = (String, String);
type ResponseAndBody = (
    http::Response<Body>,
    futures::channel::oneshot::Receiver<()>,
);
type HandlerResponse = std::result::Result<ResponseAndBody, types::ErrorCode>;

/// A request rejected before guest delivery may be retried with backoff.
#[derive(Debug)]
pub(crate) struct AdmissionError(&'static str);

impl std::fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for AdmissionError {}

/// Limits and checkpoint policy for stateful component instances.
#[derive(Clone, Debug)]
pub struct StatefulConfig {
    pub idle_timeout: Duration,
    pub snapshot_interval: Duration,
    pub lifecycle_timeout: Duration,
    pub drain_timeout: Duration,
    pub max_instances: usize,
    pub max_requests_per_instance: usize,
    pub max_memory_bytes: Option<usize>,
    pub request_timeout: Option<crate::Range<Duration>>,
}

impl Default for StatefulConfig {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_secs(300),
            snapshot_interval: Duration::from_secs(60),
            lifecycle_timeout: Duration::from_secs(30),
            drain_timeout: Duration::from_secs(30),
            max_instances: 1024,
            max_requests_per_instance: 64,
            max_memory_bytes: None,
            request_timeout: None,
        }
    }
}

impl StatefulConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.max_instances > 0,
            "stateful instance limit must be greater than zero"
        );
        anyhow::ensure!(
            self.max_requests_per_instance > 0
                && self.max_requests_per_instance <= Semaphore::MAX_PERMITS,
            "stateful request limit must be between 1 and {}",
            Semaphore::MAX_PERMITS
        );
        anyhow::ensure!(
            self.max_memory_bytes.is_none_or(|bytes| bytes > 0),
            "stateful memory limit must be greater than zero"
        );
        anyhow::ensure!(
            self.request_timeout.is_none_or(|range| match range {
                crate::Range::Value(value) => !value.is_zero() && Instant::now().checked_add(value).is_some(),
                crate::Range::Bounds(lower, upper) => !lower.is_zero() && lower < upper && Instant::now().checked_add(upper).is_some(),
            }),
            "stateful request timeout must be positive with ordered bounds within the monotonic clock range"
        );
        anyhow::ensure!(
            !self.lifecycle_timeout.is_zero() && !self.drain_timeout.is_zero(),
            "stateful lifecycle and drain timeouts must be greater than zero"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Starting,
    Active,
    Snapshotting,
    Draining,
    Closed,
}

struct AdmissionState {
    phase: Phase,
    in_flight: usize,
    last_activity: Instant,
    last_snapshot: Instant,
    deadlines: HashMap<u64, Instant>,
    next_deadline_id: u64,
}

/// The ownership fence survives handler draining, snapshotting and native cleanup.
/// Admission and phase transitions use the same lock, preventing a reservation
/// from arriving between the idle check and closing the gate.
struct WorkerControl {
    state: Mutex<AdmissionState>,
    changed: Notify,
    slots: Arc<Semaphore>,
}

impl WorkerControl {
    fn new(max_requests: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(AdmissionState {
                phase: Phase::Starting,
                in_flight: 0,
                last_activity: Instant::now(),
                last_snapshot: Instant::now(),
                deadlines: HashMap::new(),
                next_deadline_id: 0,
            }),
            changed: Notify::new(),
            slots: Arc::new(Semaphore::new(max_requests)),
        })
    }

    fn phase(&self) -> Phase {
        self.state.lock().unwrap().phase
    }

    fn activate(&self) {
        let mut state = self.state.lock().unwrap();
        if state.phase == Phase::Starting {
            state.phase = Phase::Active;
        }
        drop(state);
        self.changed.notify_waiters();
    }

    fn resume(&self) {
        let mut state = self.state.lock().unwrap();
        if state.phase == Phase::Snapshotting {
            state.phase = Phase::Active;
        }
        state.last_snapshot = Instant::now();
        drop(state);
        self.changed.notify_waiters();
    }

    fn stop(&self) {
        let mut state = self.state.lock().unwrap();
        if state.phase != Phase::Closed {
            state.phase = Phase::Draining;
        }
        drop(state);
        self.changed.notify_waiters();
    }

    fn finish(&self) {
        self.state.lock().unwrap().phase = Phase::Closed;
        self.changed.notify_waiters();
    }

    fn maintain(&self, config: &StatefulConfig) {
        let mut state = self.state.lock().unwrap();
        if state.phase != Phase::Active {
            return;
        }
        if state.in_flight == 0 && state.last_activity.elapsed() >= config.idle_timeout {
            state.phase = Phase::Draining;
        } else if !config.snapshot_interval.is_zero()
            && state.last_snapshot.elapsed() >= config.snapshot_interval
        {
            state.phase = Phase::Snapshotting;
        } else {
            return;
        }
        drop(state);
        self.changed.notify_waiters();
    }

    fn idle_since(&self) -> Option<Instant> {
        let state = self.state.lock().unwrap();
        (state.phase == Phase::Active && state.in_flight == 0).then_some(state.last_activity)
    }

    fn drained_phase(&self) -> Option<Phase> {
        let state = self.state.lock().unwrap();
        (state.in_flight == 0 && matches!(state.phase, Phase::Snapshotting | Phase::Draining))
            .then_some(state.phase)
    }

    async fn wait_closed(&self) {
        loop {
            let changed = self.changed.notified();
            if self.phase() == Phase::Closed {
                return;
            }
            changed.await;
        }
    }

    async fn wait_paused(&self) {
        loop {
            let changed = self.changed.notified();
            if matches!(
                self.phase(),
                Phase::Snapshotting | Phase::Draining | Phase::Closed
            ) {
                return;
            }
            changed.await;
        }
    }

    /// Observe the earliest dispatched handler, including its response body.
    /// New arrivals must never extend an existing handler's absolute deadline.
    async fn wait_request_deadline(&self) {
        loop {
            let changed = self.changed.notified();
            let earliest = self.state.lock().unwrap().deadlines.values().min().copied();
            if let Some(deadline) = earliest {
                if deadline <= Instant::now() {
                    return;
                }
                tokio::select! {
                    _ = changed => (),
                    _ = tokio::time::sleep_until(deadline.into()) => (),
                }
            } else {
                changed.await;
            }
        }
    }

    /// Waiting callers also consume a slot, but are not counted as guest work:
    /// a paused caller must never prevent the snapshot it is waiting for.
    async fn reserve(self: &Arc<Self>) -> Result<Option<InFlightGuard>> {
        let slot = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| AdmissionError("stateful instance request capacity reached"))?;
        loop {
            let changed = self.changed.notified();
            {
                let mut state = self.state.lock().unwrap();
                match state.phase {
                    Phase::Starting | Phase::Active => {
                        state.in_flight += 1;
                        return Ok(Some(InFlightGuard {
                            control: self.clone(),
                            _slot: slot,
                            deadline_id: None,
                        }));
                    }
                    Phase::Closed => return Ok(None),
                    Phase::Snapshotting | Phase::Draining => {}
                }
            }
            changed.await;
        }
    }
}

struct InFlightGuard {
    control: Arc<WorkerControl>,
    _slot: OwnedSemaphorePermit,
    deadline_id: Option<u64>,
}

impl InFlightGuard {
    fn dispatched(&mut self, timeout: Option<Duration>) -> Result<()> {
        if let Some(timeout) = timeout {
            let deadline = Instant::now()
                .checked_add(timeout)
                .context("stateful request timeout exceeds the monotonic clock range")?;
            let mut state = self.control.state.lock().unwrap();
            let id = state.next_deadline_id;
            state.next_deadline_id = id
                .checked_add(1)
                .expect("stateful request counter exhausted");
            state.deadlines.insert(id, deadline);
            self.deadline_id = Some(id);
            drop(state);
            self.control.changed.notify_waiters();
        }
        Ok(())
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut state = self.control.state.lock().unwrap();
        state.in_flight -= 1;
        if let Some(id) = self.deadline_id {
            state.deadlines.remove(&id);
        }
        state.last_activity = Instant::now();
        drop(state);
        self.control.changed.notify_waiters();
    }
}

struct HttpTask {
    request: http::Request<Body>,
    response_tx: oneshot::Sender<Result<http::Response<Body>>>,
    in_flight: InFlightGuard,
    parent_span: tracing::Span,
    queue_span: tracing::Span,
}

struct HandleRequestTask<F: RuntimeFactors> {
    service: Arc<StatefulHttpService>,
    getter: fn(&mut StoreData<F>) -> WasiHttpCtxView<'_>,
    task: HttpTask,
    component_id: Arc<str>,
    instance_id: Arc<str>,
    request_timeout: Option<Duration>,
}

impl<F: RuntimeFactors> HandleRequestTask<F> {
    fn run(
        self,
        accessor: &Accessor<StoreData<F>>,
    ) -> impl std::future::Future<Output = wasmtime::Result<()>> + Send {
        let Self {
            service,
            getter,
            task,
            component_id,
            instance_id,
            request_timeout,
        } = self;
        let HttpTask {
            request,
            response_tx,
            mut in_flight,
            parent_span,
            queue_span,
        } = task;
        let span = tracing::info_span!(
            parent: &parent_span,
            "spin_trigger_http.execute_wasm",
            "otel.name" = format!("execute_wasm_component {component_id}"),
            component_id = %component_id,
            instance_id = %instance_id,
            "http.request.method" = %request.method(),
            "url.path" = %request.uri().path(),
        );
        async move {
            // Close the queue interval only once Wasmtime actually polls the
            // handler task, rather than when the receiver schedules it.
            queue_span.record("outcome", "dispatched");
            drop(queue_span);
            in_flight
                .dispatched(request_timeout)
                .map_err(wasmtime::Error::from_anyhow)?;
            match handle_single_request::<F>(accessor, &service, getter, request).await {
                Ok(Ok((response, body_rx))) => {
                    if response_tx.send(Ok(response)).is_ok() {
                        let _ = body_rx.await;
                    }
                }
                Ok(Err(error)) => {
                    // A typed HTTP error is an ordinary failed request, not a trap.
                    let _ =
                        response_tx.send(Err(anyhow::anyhow!("HTTP handler returned {error:?}")));
                }
                Err(e) => {
                    // Propagate traps to run_concurrent: continuing a trapped
                    // instance, or calling snapshot on it, is unsafe.
                    let _ = response_tx.send(Err(anyhow::anyhow!("{e:#}")));
                    return Err(wasmtime::Error::from_anyhow(e));
                }
            }
            drop(in_flight);
            Ok(())
        }
        .instrument(span)
    }
}

/// Receive external channel and timer wakes as an accessor task, so they are
/// driven by the same event loop as the concurrent guest handlers.
struct ReceiverTask<F: RuntimeFactors> {
    task_rx: mpsc::Receiver<HttpTask>,
    service: Arc<StatefulHttpService>,
    getter: fn(&mut StoreData<F>) -> WasiHttpCtxView<'_>,
    control: Arc<WorkerControl>,
    drained: oneshot::Sender<mpsc::Receiver<HttpTask>>,
    component_id: Arc<str>,
    instance_id: Arc<str>,
    request_timeout: Option<Duration>,
}

impl<F: RuntimeFactors> ReceiverTask<F> {
    async fn run(self, accessor: &Accessor<StoreData<F>>) -> wasmtime::Result<()> {
        let mut task_rx = self.task_rx;
        let mut receiving = true;
        loop {
            let changed = self.control.changed.notified();
            if self.control.drained_phase().is_some() {
                let _ = self.drained.send(task_rx);
                return Ok(());
            }
            tokio::select! {
                biased;
                task = task_rx.recv(), if receiving => {
                    let Some(task) = task else {
                        receiving = false;
                        self.control.stop();
                        continue;
                    };
                    let handler = HandleRequestTask::<F> {
                        service: self.service.clone(),
                        getter: self.getter,
                        task,
                        component_id: self.component_id.clone(),
                        instance_id: self.instance_id.clone(),
                        request_timeout: self.request_timeout,
                    };
                    accessor.spawn(async move |accessor| handler.run(accessor).await)?;
                }
                _ = changed => {}
            }
        }
    }
}

#[derive(Clone)]
struct StatefulWorker {
    task_tx: mpsc::Sender<HttpTask>,
    control: Arc<WorkerControl>,
}

/// Single-process ownership registry. An entry is removed only after the Wasm
/// store has been destroyed and its storage owners have quiesced.
pub struct StatefulInstanceManager<F: RuntimeFactors> {
    workers: RwLock<HashMap<InstanceKey, StatefulWorker>>,
    trigger_app: Arc<TriggerApp<F>>,
    config: StatefulConfig,
    stopping: AtomicBool,
    server: Arc<OnceLock<Weak<crate::HttpServer<F>>>>,
}

impl<F: RuntimeFactors> StatefulInstanceManager<F> {
    pub fn new(
        trigger_app: Arc<TriggerApp<F>>,
        config: StatefulConfig,
        server: Arc<OnceLock<Weak<crate::HttpServer<F>>>>,
    ) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            workers: RwLock::new(HashMap::new()),
            trigger_app,
            config,
            stopping: AtomicBool::new(false),
            server,
        })
    }

    pub async fn handle_request(
        self: &Arc<Self>,
        req: http::Request<Body>,
        component_id: &str,
        instance_id: &str,
    ) -> Result<http::Response<Body>> {
        self.ensure_stateful(component_id)?;
        let request_span = tracing::Span::current();
        let response_rx = self
            .admit_request(req, component_id, instance_id, request_span)
            .await?;
        response_rx
            .await
            .context("stateful instance terminated during the request")?
    }

    #[tracing::instrument(
        name = "spin.stateful.request_admission",
        skip_all,
        fields(component_id, instance_id)
    )]
    async fn admit_request(
        self: &Arc<Self>,
        req: http::Request<Body>,
        component_id: &str,
        instance_id: &str,
        request_span: tracing::Span,
    ) -> Result<oneshot::Receiver<Result<http::Response<Body>>>> {
        let key = (component_id.to_owned(), instance_id.to_owned());
        // A closed worker has completed cleanup; only then can this loop create
        // another generation. Requests already delivered are never retried.
        loop {
            let worker = {
                let mut workers = self.workers.write().await;
                if self.stopping.load(Ordering::Acquire) {
                    return Err(AdmissionError("stateful runtime is shutting down").into());
                }
                if let Some(worker) = workers.get(&key) {
                    worker.clone()
                } else {
                    if workers.len() >= self.config.max_instances {
                        if let Some((_, victim)) = workers
                            .iter()
                            .filter_map(|(key, worker)| {
                                worker.control.idle_since().map(|at| ((key, worker), at))
                            })
                            .min_by_key(|(_, at)| *at)
                            .map(|(entry, _)| entry)
                        {
                            victim.control.stop();
                        }
                        return Err(AdmissionError(
                            "stateful instance capacity reached; retry after an instance has drained"
                        ).into());
                    }
                    let worker = self.spawn_worker(key.clone(), &request_span);
                    workers.insert(key.clone(), worker.clone());
                    worker
                }
            };
            let Some(in_flight) = worker.control.reserve().await? else {
                continue;
            };
            let (response_tx, response_rx) = oneshot::channel();
            let task = HttpTask {
                request: req,
                response_tx,
                in_flight,
                parent_span: request_span.clone(),
                queue_span: tracing::info_span!(
                    parent: &request_span,
                    "spin.stateful.request_queue",
                    component_id,
                    instance_id,
                    phase = ?worker.control.phase(),
                    outcome = "cancelled",
                ),
            };
            worker.task_tx.try_send(task).map_err(|_| {
                AdmissionError("stateful instance stopped before accepting the request")
            })?;
            return Ok::<_, anyhow::Error>(response_rx);
        }
    }

    fn ensure_stateful(&self, component_id: &str) -> Result<()> {
        let component = self
            .trigger_app
            .app()
            .get_component(component_id)
            .with_context(|| format!("no such component {component_id:?}"))?;
        anyhow::ensure!(
            component
                .get_metadata(spin_locked_app::STATEFUL_KEY)?
                .unwrap_or(false),
            "component {component_id:?} is not a stateful component and cannot be addressed via spin.alt"
        );
        Ok(())
    }

    fn spawn_worker(
        self: &Arc<Self>,
        key: InstanceKey,
        parent_span: &tracing::Span,
    ) -> StatefulWorker {
        let (task_tx, task_rx) = mpsc::channel(self.config.max_requests_per_instance);
        let control = WorkerControl::new(self.config.max_requests_per_instance);
        let worker = StatefulWorker {
            task_tx,
            control: control.clone(),
        };
        let manager = self.clone();
        let startup_span = tracing::info_span!(
            parent: parent_span,
            "spin.stateful.startup",
            component_id = key.0,
            instance_id = key.1,
        );
        tokio::spawn(async move {
            if let Err(e) = run_stateful_worker::<F>(
                manager.trigger_app.clone(),
                &key.0,
                &key.1,
                task_rx,
                control.clone(),
                &manager.config,
                &manager.server,
                startup_span,
            )
            .await
            {
                tracing::error!(
                    component_id = key.0,
                    instance_id = key.1,
                    "stateful instance terminated: {e:#}"
                );
            }
            // Native quiescence has completed. Holding the entry until here is
            // the generation fence, including when initialize or a handler traps.
            let mut workers = manager.workers.write().await;
            if workers
                .get(&key)
                .is_some_and(|worker| Arc::ptr_eq(&worker.control, &control))
            {
                workers.remove(&key);
            }
            control.finish();
        });
        worker
    }

    pub fn start_idle_checker(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let Some(manager) = weak.upgrade() else {
                    return;
                };
                if manager.stopping.load(Ordering::Acquire) {
                    return;
                }
                for worker in manager.workers.read().await.values() {
                    worker.control.maintain(&manager.config);
                }
            }
        });
    }

    /// Stop admission, drain accepted calls, and await all generation fences.
    pub async fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        let controls: Vec<_> = self
            .workers
            .read()
            .await
            .values()
            .map(|worker| {
                worker.control.stop();
                worker.control.clone()
            })
            .collect();
        futures::future::join_all(controls.iter().map(|control| control.wait_closed())).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_stateful_worker<F: RuntimeFactors>(
    trigger_app: Arc<TriggerApp<F>>,
    component_id: &str,
    instance_id: &str,
    task_rx: mpsc::Receiver<HttpTask>,
    control: Arc<WorkerControl>,
    config: &StatefulConfig,
    server: &Arc<OnceLock<Weak<crate::HttpServer<F>>>>,
    startup_span: tracing::Span,
) -> Result<()> {
    let (mut store, lifecycle_active) = async {
        let mut builder = trigger_app.prepare(component_id)?;
        if let Some(limit) = config.max_memory_bytes {
            builder.store_builder().max_memory_size(limit);
        }
        let lifecycle_active = Arc::new(AtomicBool::new(true));
        if let Some(outbound) =
            builder.factor_builder::<spin_factor_outbound_http::OutboundHttpFactor>()
        {
            let server = server
                .get()
                .and_then(Weak::upgrade)
                .context("stateful HTTP server is unavailable")?;
            outbound.set_self_request_origin(server.self_request_origin()?);
            outbound.set_request_interceptor(
                crate::outbound_http::OutboundHttpInterceptor::new_stateful(
                    server,
                    component_id.to_owned(),
                    instance_id.to_owned(),
                    lifecycle_active.clone(),
                ),
            )?;
        }
        if let Some(kv) = builder.factor_builder::<spin_factor_key_value::KeyValueFactor>() {
            kv.set_instance_id(format!("{component_id}/{instance_id}"));
        }
        if let Some(sqlite) = builder.factor_builder::<spin_factor_sqlite::SqliteFactor>() {
            sqlite.prepare_instance(component_id, instance_id).await?;
        }
        let store: wasmtime::Store<StoreData<F>> = builder.instantiate_store(())?.into_inner();
        Ok::<_, anyhow::Error>((store, lifecycle_active))
    }
    .instrument(tracing::info_span!(
        parent: &startup_span,
        "spin.stateful.prepare",
        component_id,
        instance_id,
    ))
    .await?;
    // A CPU-bound guest must yield so outer lifecycle/drain deadlines can fire.
    store.epoch_deadline_async_yield_and_update(1);
    store.set_epoch_deadline(1);
    let owners = store
        .data_mut()
        .factors_instance_state_mut()
        .get::<spin_factor_sqlite::SqliteFactor>()
        .map(|sqlite| sqlite.database_owners())
        .unwrap_or_default();
    let result = std::panic::AssertUnwindSafe(serve_instance::<F>(
        &mut store,
        trigger_app,
        component_id,
        instance_id,
        task_rx,
        control.clone(),
        config,
        &owners,
        &lifecycle_active,
        startup_span,
    ))
    .catch_unwind()
    .await;
    // Cancelling a Wasm future does not stop already accepted native SQL. Drop
    // guest handles (rolling back unfinished transactions), then await owners.
    control.stop();
    drop(store);
    quiesce_databases(&owners)
        .instrument(tracing::info_span!(
            "spin.stateful.storage_quiesce",
            component_id,
            instance_id,
            reason = "cleanup",
        ))
        .await?;
    match result {
        Ok(result) => result,
        Err(_) => anyhow::bail!("stateful worker panicked"),
    }
}

async fn quiesce_databases(owners: &[Arc<dyn spin_factor_sqlite::InstanceDatabase>]) -> Result<()> {
    // Settle every owner before inspecting errors; an error from one owner must
    // not bypass cleanup of another database with native work still running.
    for result in futures::future::join_all(owners.iter().map(|owner| owner.quiesce())).await {
        result.context("stateful storage failed to quiesce")?;
    }
    Ok(())
}

fn finish_snapshot(
    owners: &[Arc<dyn spin_factor_sqlite::InstanceDatabase>],
    control: &WorkerControl,
    lifecycle_active: &AtomicBool,
) -> Result<bool> {
    anyhow::ensure!(
        !owners.iter().any(|owner| owner.has_open_transactions()),
        "lifecycle::snapshot returned with an unfinished SQLite transaction"
    );
    if control.phase() == Phase::Draining {
        return Ok(true);
    }
    lifecycle_active.store(false, Ordering::Release);
    control.resume();
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn serve_instance<F: RuntimeFactors>(
    store: &mut wasmtime::Store<StoreData<F>>,
    trigger_app: Arc<TriggerApp<F>>,
    component_id: &str,
    instance_id: &str,
    mut task_rx: mpsc::Receiver<HttpTask>,
    control: Arc<WorkerControl>,
    config: &StatefulConfig,
    owners: &[Arc<dyn spin_factor_sqlite::InstanceDatabase>],
    lifecycle_active: &AtomicBool,
    startup_span: tracing::Span,
) -> Result<()> {
    let pre = trigger_app.get_instance_pre(component_id)?;
    let instance =
        tokio::time::timeout(config.lifecycle_timeout, pre.instantiate_async(&mut *store))
            .instrument(tracing::info_span!(
                parent: &startup_span,
                "spin.stateful.instantiate",
                component_id,
                instance_id,
            ))
            .await
            .context("Wasm instantiation timed out")??;
    let task_tracing = crate::stateful_tracing::TaskTracing::install(store);
    let lifecycle_idx = instance
        .get_export_index(&mut *store, None, LIFECYCLE_EXPORT)
        .with_context(|| format!("component does not export {LIFECYCLE_EXPORT}"))?;
    let initialize_idx = instance
        .get_export_index(&mut *store, Some(&lifecycle_idx), "initialize")
        .context("missing lifecycle::initialize export")?;
    let snapshot_idx = instance
        .get_export_index(&mut *store, Some(&lifecycle_idx), "snapshot")
        .context("missing lifecycle::snapshot export")?;
    let initialize = instance.get_typed_func::<(String,), ()>(&mut *store, &initialize_idx)?;
    let snapshot = instance.get_typed_func::<(), ()>(&mut *store, &snapshot_idx)?;
    let id = instance_id.to_owned();
    tokio::time::timeout(
        config.lifecycle_timeout,
        call_lifecycle(store, &task_tracing, initialize, (id,)),
    )
    .instrument(tracing::info_span!(
        parent: &startup_span,
        "spin.stateful.initialize",
        component_id,
        instance_id,
    ))
    .await
    .context("lifecycle::initialize timed out")?
    .map_err(|e| anyhow::anyhow!("lifecycle::initialize failed: {e:#}"))?;
    lifecycle_active.store(false, Ordering::Release);
    control.activate();
    drop(startup_span);

    let service = Arc::new(match ServiceIndices::new(pre) {
        Ok(indices) => StatefulHttpService::Current(indices.load(&mut *store, &instance)?),
        Err(_) => StatefulHttpService::March2026(
            spin_factor_outbound_http::wasi_2026_03_15::ServiceIndices::new(pre)?
                .load(&mut *store, &instance)?,
        ),
    });
    let getter = (|data: &mut StoreData<F>| wasi_http::<F>(data).unwrap())
        as fn(&mut StoreData<F>) -> WasiHttpCtxView<'_>;
    let request_timeout = config
        .request_timeout
        .map(|range| rand::rng().random_range(range));
    loop {
        let (drained_tx, drained_rx) = oneshot::channel();
        let receiver = ReceiverTask::<F> {
            task_rx,
            service: service.clone(),
            getter,
            control: control.clone(),
            drained: drained_tx,
            component_id: Arc::from(component_id),
            instance_id: Arc::from(instance_id),
            request_timeout,
        };
        let drain_deadline = async {
            control.wait_paused().await;
            tokio::time::sleep(config.drain_timeout)
                .instrument(tracing::info_span!(
                    "spin.stateful.drain",
                    component_id,
                    instance_id,
                    reason = if control.phase() == Phase::Draining {
                        "final"
                    } else {
                        "periodic"
                    },
                ))
                .await;
        };
        // Timeouts must surround run_concurrent, not live inside its main
        // closure, so CPU-bound guest work cannot starve the host deadline.
        task_rx = tokio::select! {
            result = task_tracing.scope(store.run_concurrent(async |accessor| {
                accessor.spawn(async move |accessor| receiver.run(accessor).await)?;
                let task_rx = drained_rx.await.context("stateful receiver stopped")?;
                // A handler can return its response before its guest task exits.
                // Finish that work before allowing an exclusive snapshot.
                futures::future::poll_fn(|cx| accessor.poll_no_interesting_tasks(cx)).await;
                Ok::<_, anyhow::Error>(task_rx)
            })) => result??,
            _ = drain_deadline => anyhow::bail!("stateful handlers did not drain before the deadline"),
            _ = control.wait_request_deadline() => anyhow::bail!("stateful request deadline exceeded; retiring the generation (delivered work is not retried)"),
        };
        let finished = async {
            tokio::time::timeout(config.lifecycle_timeout, quiesce_databases(owners))
                .instrument(tracing::info_span!(
                    "spin.stateful.storage_quiesce",
                    component_id,
                    instance_id,
                    reason = "before_snapshot",
                ))
                .await
                .context("instance storage did not quiesce before the lifecycle deadline")??;
            if owners.iter().any(|owner| owner.has_open_transactions()) {
                if control.phase() == Phase::Draining {
                    anyhow::bail!("cannot take final snapshot with an open SQLite transaction");
                }
                control.resume();
                return Ok(false);
            }
            lifecycle_active.store(true, Ordering::Release);
            tokio::time::timeout(
                config.lifecycle_timeout,
                call_lifecycle(store, &task_tracing, snapshot, ()),
            )
            .instrument(tracing::info_span!(
                "spin.stateful.snapshot_hook",
                component_id,
                instance_id,
            ))
            .await
            .context("lifecycle::snapshot timed out")?
            .map_err(|e| anyhow::anyhow!("lifecycle::snapshot failed: {e:#}"))?;
            tokio::time::timeout(config.lifecycle_timeout, quiesce_databases(owners))
                .instrument(tracing::info_span!(
                    "spin.stateful.storage_quiesce",
                    component_id,
                    instance_id,
                    reason = "after_snapshot",
                ))
                .await
                .context("instance storage did not quiesce before the lifecycle deadline")??;
            finish_snapshot(owners, &control, lifecycle_active)
        }
        .instrument(tracing::info_span!(
            "spin.stateful.snapshot",
            component_id,
            instance_id,
            reason = if control.phase() == Phase::Draining {
                "final"
            } else {
                "periodic"
            },
        ))
        .await?;
        if finished {
            return Ok(());
        }
    }
}

/// A lifecycle result alone does not mean its guest task has exited. Keep the
/// store running until post-return work finishes before reopening admission.
async fn call_lifecycle<T, Params>(
    store: &mut wasmtime::Store<T>,
    task_tracing: &crate::stateful_tracing::TaskTracing,
    function: wasmtime::component::TypedFunc<Params, ()>,
    params: Params,
) -> wasmtime::Result<()>
where
    T: Send + 'static,
    Params: wasmtime::component::ComponentNamedList + wasmtime::component::Lower + Send + 'static,
{
    task_tracing
        .scope(store.run_concurrent(async |accessor| {
            function.call_concurrent(accessor, params).await?;
            futures::future::poll_fn(|cx| accessor.poll_no_interesting_tasks(cx)).await;
            Ok(())
        }))
        .await?
}

/// WASIp3 interfaces accepted by the persistent stateful store runner.
enum StatefulHttpService {
    Current(wasmtime_wasi_http::p3::bindings::Service),
    March2026(spin_factor_outbound_http::wasi_2026_03_15::Service),
}

/// Keep the handler admitted until its response body has been consumed or
/// dropped. A snapshot must not race a guest still producing that body.
struct NotifyOnDropBody<B> {
    body: B,
    _tx: futures::channel::oneshot::Sender<()>,
}

impl<B: http_body::Body + Unpin> http_body::Body for NotifyOnDropBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<http_body::Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

async fn handle_single_request<F: RuntimeFactors>(
    accessor: &Accessor<StoreData<F>>,
    service: &StatefulHttpService,
    getter: fn(&mut StoreData<F>) -> WasiHttpCtxView<'_>,
    req: http::Request<Body>,
) -> Result<HandlerResponse> {
    let (request_handle, request_io_result) = accessor.with(|mut store| {
        let view = wasi_http::<F>(store.data_mut())?;
        let (request, io_result) = p3::Request::from_http(view.hooks, req);
        anyhow::Ok((view.table.push(request)?, io_result))
    })?;

    // Both interfaces use the same native Request/Response resources. The RC
    // variant keeps existing stateful guests working after the WASIp3 upgrade.
    let response = match service {
        StatefulHttpService::Current(service) => {
            service
                .wasi_http_handler()
                .call_handle(accessor, request_handle)
                .await?
        }
        StatefulHttpService::March2026(service) => service
            .wasi_http0_3_0_rc_2026_03_15_handler()
            .call_handle(accessor, request_handle)
            .await?
            .map_err(Into::into),
    };

    let response = match response {
        Ok(response) => response,
        Err(error) => return Ok(Err(error)),
    };
    // Extract the response resource from the table.
    let response = accessor
        .with(|mut store| anyhow::Ok(wasi_http::<F>(store.get())?.table.delete(response)?))?;

    // Convert to an http::Response.
    let response = accessor
        .with(|mut store| response.into_http_with_getter(&mut store, request_io_result, getter))?;

    // Wrap the response body so we are notified once Hyper has read it fully.
    let (response_body_tx, response_body_rx) = futures::channel::oneshot::channel();
    let response = response.map(|body| {
        NotifyOnDropBody {
            body,
            _tx: response_body_tx,
        }
        .boxed_unsync()
    });

    Ok(Ok((response, response_body_rx)))
}

fn wasi_http<F: RuntimeFactors>(data: &mut StoreData<F>) -> Result<WasiHttpCtxView<'_>> {
    spin_factor_outbound_http::OutboundHttpFactor::get_wasi_http_impl(
        data.factors_instance_state_mut(),
    )
    .context("missing OutboundHttpFactor")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_timeout_must_fit_the_monotonic_clock() {
        let config = StatefulConfig {
            request_timeout: Some(crate::Range::Value(Duration::MAX)),
            ..Default::default()
        };
        assert!(config.validate().is_err());
    }

    #[tokio::test]
    async fn dispatched_request_deadlines_are_independent_and_include_the_body_guard() {
        let control = WorkerControl::new(3);
        let mut first = control.reserve().await.unwrap().unwrap();
        assert!(
            control.state.lock().unwrap().deadlines.is_empty(),
            "startup queue time is not handler time"
        );
        control.activate();
        first.dispatched(Some(Duration::from_secs(2))).unwrap();
        let first_deadline = *control
            .state
            .lock()
            .unwrap()
            .deadlines
            .values()
            .next()
            .unwrap();
        let mut second = control.reserve().await.unwrap().unwrap();
        second.dispatched(Some(Duration::from_secs(30))).unwrap();
        let queued = control.reserve().await.unwrap().unwrap();
        {
            let state = control.state.lock().unwrap();
            assert_eq!(state.deadlines.len(), 2);
            assert_eq!(
                state.deadlines.values().min().copied(),
                Some(first_deadline)
            );
        }
        // Returning response headers does not drop the in-flight guard; it is
        // held by the handler task until body consumption/cancellation ends.
        assert_eq!(control.state.lock().unwrap().deadlines.len(), 2);
        drop(first);
        assert_eq!(control.state.lock().unwrap().deadlines.len(), 1);
        drop(second);
        drop(queued);
        assert!(control.state.lock().unwrap().deadlines.is_empty());
    }

    #[tokio::test]
    async fn deadline_waiter_wakes_on_dispatch_without_requiring_lifecycle_drain() {
        let control = WorkerControl::new(1);
        control.activate();
        let waiter = tokio::spawn({
            let control = control.clone();
            async move { control.wait_request_deadline().await }
        });
        let mut request = control.reserve().await.unwrap().unwrap();
        request.dispatched(Some(Duration::from_millis(10))).unwrap();
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(control.phase(), Phase::Active);
        drop(request);
    }

    #[tokio::test]
    async fn cleanup_failure_still_awaits_every_database_owner() {
        struct Database {
            fail: bool,
            done: Arc<AtomicBool>,
        }
        #[spin_core::async_trait]
        impl spin_factor_sqlite::InstanceDatabase for Database {
            async fn quiesce(&self) -> Result<()> {
                if self.fail {
                    self.done.store(true, Ordering::Release);
                    anyhow::bail!("first database cleanup failed");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
                self.done.store(true, Ordering::Release);
                Ok(())
            }

            fn has_open_transactions(&self) -> bool {
                false
            }
        }
        let first_done = Arc::new(AtomicBool::new(false));
        let second_done = Arc::new(AtomicBool::new(false));
        let owners: Vec<Arc<dyn spin_factor_sqlite::InstanceDatabase>> = vec![
            Arc::new(Database {
                fail: true,
                done: first_done.clone(),
            }),
            Arc::new(Database {
                fail: false,
                done: second_done.clone(),
            }),
        ];
        assert!(quiesce_databases(&owners).await.is_err());
        assert!(first_done.load(Ordering::Acquire));
        assert!(second_done.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn async_lifecycle_hooks_await_io_and_preserve_the_instance() -> Result<()> {
        let mut config = wasmtime::Config::new();
        config
            .wasm_component_model_async(true)
            .concurrency_support(true);
        let engine = wasmtime::Engine::new(&config)?;
        // Return before awaiting I/O, so the test covers work that remains
        // after the lifecycle result is available to the host.
        let wat = include_str!("stateful-fixtures/lifecycle.wat").replace(
            "call $pause\n      call $return",
            "call $return\n      call $pause",
        );
        let component = wasmtime::component::Component::new(&engine, wat)?;
        let mut linker = wasmtime::component::Linker::<usize>::new(&engine);
        linker.root().func_wrap_async("pause", |mut store, ()| {
            Box::new(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                *store.data_mut() += 1;
                Ok(())
            })
        })?;
        let mut store = wasmtime::Store::new(&engine, 0);
        let instance = linker.instantiate_async(&mut store, &component).await?;
        let task_tracing = crate::stateful_tracing::TaskTracing::install(&mut store);
        let lifecycle = instance
            .get_export_index(&mut store, None, LIFECYCLE_EXPORT)
            .unwrap();
        let initialize = instance
            .get_export_index(&mut store, Some(&lifecycle), "initialize")
            .unwrap();
        let snapshot = instance
            .get_export_index(&mut store, Some(&lifecycle), "snapshot")
            .unwrap();
        let initialize = instance.get_typed_func::<(String,), ()>(&mut store, &initialize)?;
        let snapshot = instance.get_typed_func::<(), ()>(&mut store, &snapshot)?;
        let get = instance.get_typed_func::<(), (u32,)>(&mut store, "get")?;
        call_lifecycle(
            &mut store,
            &task_tracing,
            initialize,
            ("entity".to_owned(),),
        )
        .await?;
        assert_eq!(
            *store.data(),
            1,
            "initialize must finish before admission opens"
        );
        for expected in 2..=3 {
            call_lifecycle(&mut store, &task_tracing, snapshot, ()).await?;
            assert_eq!(
                *store.data(),
                expected,
                "snapshot must finish before admission reopens"
            );
        }
        assert_eq!(
            *store.data(),
            3,
            "all hooks must finish their async host I/O"
        );
        assert_eq!(get.call_async(&mut store, ()).await?, (2,));
        Ok(())
    }

    #[tokio::test]
    async fn cpu_bound_snapshot_obeys_the_outer_deadline() -> Result<()> {
        let mut config = wasmtime::Config::new();
        config
            .wasm_component_model_async(true)
            .epoch_interruption(true);
        let engine = wasmtime::Engine::new(&config)?;
        let wat = include_str!("stateful-fixtures/lifecycle.wat").replace(
            "(func (export \"snapshot\") (result i32)",
            "(func (export \"snapshot\") (result i32) (loop br 0)",
        );
        let component = wasmtime::component::Component::new(&engine, wat)?;
        let mut linker = wasmtime::component::Linker::<()>::new(&engine);
        linker.root().func_wrap("pause", |_, ()| Ok(()))?;
        let mut store = wasmtime::Store::new(&engine, ());
        store.epoch_deadline_async_yield_and_update(1);
        store.set_epoch_deadline(1);
        let instance = linker.instantiate_async(&mut store, &component).await?;
        let task_tracing = crate::stateful_tracing::TaskTracing::install(&mut store);
        let lifecycle = instance
            .get_export_index(&mut store, None, LIFECYCLE_EXPORT)
            .unwrap();
        let snapshot = instance
            .get_export_index(&mut store, Some(&lifecycle), "snapshot")
            .unwrap();
        let snapshot = instance.get_typed_func::<(), ()>(&mut store, &snapshot)?;
        let stopped = Arc::new(AtomicBool::new(false));
        let ticker_stop = stopped.clone();
        let ticker = std::thread::spawn(move || {
            while !ticker_stop.load(Ordering::Acquire) {
                engine.increment_epoch();
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let result = tokio::time::timeout(
            Duration::from_millis(20),
            call_lifecycle(&mut store, &task_tracing, snapshot, ()),
        )
        .await;
        stopped.store(true, Ordering::Release);
        ticker.join().unwrap();
        assert!(
            result.is_err(),
            "CPU-bound Wasm must yield to its host deadline"
        );
        Ok(())
    }

    #[tokio::test]
    async fn snapshot_stops_admission_and_drains_reserved_requests() {
        let control = WorkerControl::new(2);
        control.activate();
        let request = control.reserve().await.unwrap().unwrap();
        control.maintain(&StatefulConfig {
            snapshot_interval: Duration::from_nanos(1),
            ..Default::default()
        });
        assert_eq!(control.phase(), Phase::Snapshotting);
        assert_eq!(control.drained_phase(), None);
        let reservation = control.reserve();
        tokio::pin!(reservation);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut reservation)
                .await
                .is_err()
        );
        drop(request);
        assert_eq!(control.drained_phase(), Some(Phase::Snapshotting));
        // The waiting reservation occupies capacity, but cannot block draining.
        control.resume();
        assert!(reservation.await.unwrap().is_some());
    }

    #[tokio::test]
    async fn final_snapshot_never_reopens_admission() {
        let control = WorkerControl::new(1);
        control.activate();
        control.stop();
        control.resume();
        assert_eq!(control.phase(), Phase::Draining);
        let reservation = control.reserve();
        tokio::pin!(reservation);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut reservation)
                .await
                .is_err()
        );
        control.finish();
        assert!(reservation.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn cancelled_and_completed_requests_release_bounded_capacity() {
        let control = WorkerControl::new(1);
        let request = control.reserve().await.unwrap().unwrap();
        assert!(control.reserve().await.is_err());
        drop(request);
        let request = control.reserve().await.unwrap().unwrap();
        drop(request);
        assert_eq!(control.state.lock().unwrap().in_flight, 0);
    }

    #[tokio::test]
    async fn completion_starts_the_idle_timeout() {
        let control = WorkerControl::new(1);
        control.activate();
        let request = control.reserve().await.unwrap().unwrap();
        let config = StatefulConfig {
            idle_timeout: Duration::from_millis(20),
            ..Default::default()
        };
        tokio::time::sleep(Duration::from_millis(25)).await;
        control.maintain(&config);
        assert_eq!(control.phase(), Phase::Active);
        drop(request);
        control.maintain(&config);
        assert_eq!(control.phase(), Phase::Active);
        tokio::time::sleep(Duration::from_millis(25)).await;
        control.maintain(&config);
        assert_eq!(control.phase(), Phase::Draining);
    }

    #[tokio::test]
    async fn shutdown_during_initialize_cannot_reopen_the_gate() {
        let control = WorkerControl::new(1);
        control.stop();
        control.activate();
        assert_eq!(control.phase(), Phase::Draining);
        control.finish();
        control.wait_closed().await;
    }

    #[tokio::test]
    async fn ownership_is_held_until_native_cleanup_finishes() {
        let control = WorkerControl::new(1);
        control.activate();
        control.stop();
        assert_eq!(control.drained_phase(), Some(Phase::Draining));
        let (native_done, native_wait) = oneshot::channel();
        let owner = control.clone();
        let cleanup = tokio::spawn(async move {
            native_wait.await.unwrap();
            owner.finish();
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(10), control.wait_closed())
                .await
                .is_err()
        );
        native_done.send(()).unwrap();
        cleanup.await.unwrap();
        control.wait_closed().await;
    }
}
