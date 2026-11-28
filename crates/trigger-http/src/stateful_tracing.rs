//! Carry request spans across Wasmtime's independently scheduled guest tasks.

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, MutexGuard},
};
use tracing::Span;
use wasmtime::component::{TaskGroupHook, TaskGroupId};

#[derive(Clone, Default)]
pub(crate) struct TaskTracing(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    spans: HashMap<TaskGroupId, Span>,
    current: Option<TaskGroupId>,
    polling: bool,
}

impl State {
    fn enter(&self) {
        if let Some(span) = self.current.and_then(|id| self.spans.get(&id)) {
            span.with_subscriber(|(id, subscriber)| subscriber.enter(id));
        }
    }

    fn exit(&self) {
        if let Some(span) = self.current.and_then(|id| self.spans.get(&id)) {
            span.with_subscriber(|(id, subscriber)| subscriber.exit(id));
        }
    }
}

impl TaskTracing {
    pub(crate) fn install<T>(store: &mut wasmtime::Store<T>) -> Self {
        let tracing = Self::default();
        store.task_group_hook(tracing.clone());
        tracing
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Task-group switches alone do not bracket executor polls: a stackful
    /// guest can yield while retaining its group. Always leave the span before
    /// returning Pending (or unwinding), and restore it on the next poll,
    /// which may run on another thread. No entered-span guard crosses await.
    pub(crate) async fn scope<F: Future>(&self, future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        std::future::poll_fn(|cx| {
            let guard = PollGuard(self);
            {
                let mut state = self.state();
                debug_assert!(!state.polling, "task tracing cannot be polled recursively");
                state.polling = true;
                state.enter();
            }
            let result = future.as_mut().poll(cx);
            drop(guard);
            result
        })
        .await
    }
}

struct PollGuard<'a>(&'a TaskTracing);

impl Drop for PollGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state();
        if state.polling {
            state.exit();
            state.polling = false;
        }
    }
}

impl TaskGroupHook for TaskTracing {
    fn handle_start(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        // The host call is prepared while its request future is instrumented.
        // Descendant guest/host tasks inherit this group in Wasmtime.
        self.state().spans.insert(id, Span::current());
        Ok(())
    }

    fn handle_enter(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        let mut state = self.state();
        state.current = Some(id);
        if state.polling {
            state.enter();
        }
        Ok(())
    }

    fn handle_exit(&mut self, _: TaskGroupId) -> wasmtime::Result<()> {
        let mut state = self.state();
        if state.polling {
            state.exit();
        }
        state.current = None;
        Ok(())
    }

    fn handle_finish(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        let mut state = self.state();
        if state.current == Some(id) {
            if state.polling {
                state.exit();
            }
            state.current = None;
        }
        // Wasmtime can reuse an ID after finish, including after a trap.
        state.spans.remove(&id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{task::Poll, time::Duration};
    use tracing::{Instrument, instrument::WithSubscriber};
    use wasmtime::component::{Component, Linker};

    #[tokio::test]
    async fn interleaved_guest_tasks_and_tail_work_keep_their_request_spans() -> anyhow::Result<()>
    {
        async {
            let mut config = wasmtime::Config::new();
            config
                .wasm_component_model_async(true)
                .wasm_component_model_async_stackful(true)
                .concurrency_support(true);
            let engine = wasmtime::Engine::new(&config)?;
            let wat = include_str!("stateful-fixtures/tracing.wat").replace(
                "(import \"pause\" (func $pause))",
                "(import \"pause\" (func $pause async))",
            );
            let component = Component::new(&engine, wat)?;
            let mut linker = Linker::<Vec<(u32, u32, Option<tracing::Id>)>>::new(&engine);
            linker
                .root()
                .func_wrap("log", |mut store, (request, stage): (u32, u32)| {
                    store
                        .data_mut()
                        .push((request, stage, Span::current().id()));
                    Ok(())
                })?;
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            linker.root().func_wrap_concurrent("pause", move |_, ()| {
                let barrier = barrier.clone();
                Box::pin(async move {
                    barrier.wait().await;
                    Ok(())
                })
            })?;
            let mut store = wasmtime::Store::new(&engine, Vec::new());
            let instance = linker.instantiate_async(&mut store, &component).await?;
            let function = instance.get_typed_func::<(u32,), ()>(&mut store, "run")?;
            let tracing = TaskTracing::install(&mut store);
            let spans = [
                tracing::info_span!(parent: None, "first"),
                tracing::info_span!(parent: None, "second"),
            ];
            {
                let work = tracing.scope(store.run_concurrent(async |accessor| {
                    futures::try_join!(
                        function
                            .call_concurrent(accessor, (0,))
                            .instrument(spans[0].clone()),
                        function
                            .call_concurrent(accessor, (1,))
                            .instrument(spans[1].clone()),
                    )?;
                    // Both response futures have resolved. Their guest tasks still
                    // own the log calls after task.return, including host I/O.
                    futures::future::poll_fn(|cx| accessor.poll_no_interesting_tasks(cx)).await;
                    Ok::<(), wasmtime::Error>(())
                }));
                let mut work = std::pin::pin!(work);
                tokio::time::timeout(
                    Duration::from_secs(5),
                    std::future::poll_fn(|cx| {
                        let result = work.as_mut().poll(cx);
                        assert!(
                            Span::current().id().is_none(),
                            "request span escaped its executor poll"
                        );
                        result
                    }),
                )
                .await???;
            }
            assert_eq!(store.data().len(), 6);
            assert_eq!(store.data()[0].1, 0);
            assert_eq!(
                store.data()[1].1,
                0,
                "both requests enter before either resumes"
            );
            for (request, _, actual) in store.data() {
                assert_eq!(*actual, spans[*request as usize].id());
            }
            assert!(tracing.state().spans.is_empty());
            assert!(tracing.state().current.is_none());
            anyhow::Ok(())
        }
        .with_subscriber(tracing_subscriber::registry())
        .await
    }

    #[tokio::test]
    async fn cancellation_and_traps_do_not_leave_spans_entered() -> anyhow::Result<()> {
        async {
            for trap in [false, true] {
                let mut config = wasmtime::Config::new();
                config
                    .wasm_component_model_async(true)
                    .wasm_component_model_async_stackful(true)
                    .concurrency_support(true);
                let engine = wasmtime::Engine::new(&config)?;
                let component =
                    Component::new(&engine, include_str!("stateful-fixtures/tracing.wat"))?;
                let mut linker = Linker::<()>::new(&engine);
                linker.root().func_wrap("log", move |_, _: (u32, u32)| {
                    assert!(Span::current().id().is_some());
                    if trap {
                        wasmtime::bail!("fixture trap");
                    }
                    Ok(())
                })?;
                // A blocking host import exercises a suspended stackful fiber.
                linker.root().func_wrap_async("pause", |_, ()| {
                    Box::new(std::future::pending::<wasmtime::Result<()>>())
                })?;
                let mut store = wasmtime::Store::new(&engine, ());
                let instance = linker.instantiate_async(&mut store, &component).await?;
                let function = instance.get_typed_func::<(u32,), ()>(&mut store, "run")?;
                let tracing = TaskTracing::install(&mut store);
                {
                    let span = tracing::info_span!(parent: None, "cancelled");
                    let work = tracing.scope(store.run_concurrent(async |accessor| {
                        function
                            .call_concurrent(accessor, (0,))
                            .instrument(span)
                            .await
                    }));
                    let mut work = std::pin::pin!(work);
                    std::future::poll_fn(|cx| {
                        match work.as_mut().poll(cx) {
                            Poll::Ready(result) if trap => assert!(result.is_err()),
                            Poll::Pending if !trap => {}
                            _ => panic!("unexpected fixture outcome"),
                        }
                        assert!(Span::current().id().is_none());
                        Poll::Ready(())
                    })
                    .await;
                }
                // A failed or cancelled call retires the worker. Wasmtime may
                // retain its group until the store is destroyed. The executor
                // poll must already have left the request span.
                assert!(!tracing.state().polling);
                drop(store);
                assert!(Span::current().id().is_none());
                assert!(tracing.state().spans.is_empty());
                assert!(tracing.state().current.is_none());
            }
            anyhow::Ok(())
        }
        .with_subscriber(tracing_subscriber::registry())
        .await
    }
}
