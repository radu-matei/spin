pub mod cli;
pub mod loader;

use heck::ToTitleCase;
use std::future::Future;

use clap::Args;
use spin_core::Linker;
use spin_factors::RuntimeFactors;
use spin_factors_executor::{FactorsExecutorApp, FactorsInstanceBuilder};

pub use spin_app::App;

/// A trigger's cooperative shutdown request. Repeated signals are idempotent:
/// `spin up` can forward SIGTERM after a trigger already received terminal SIGINT.
#[derive(Clone, Debug)]
pub struct ShutdownSignal(tokio::sync::watch::Sender<bool>);

impl Default for ShutdownSignal {
    fn default() -> Self {
        Self(tokio::sync::watch::channel(false).0)
    }
}

impl ShutdownSignal {
    pub fn request(&self) {
        self.0.send_replace(true);
    }

    pub async fn cancelled(&self) {
        let mut receiver = self.0.subscribe();
        while !*receiver.borrow_and_update() {
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

/// Type alias for a [`spin_factors_executor::FactorsExecutorApp`] specialized to a [`Trigger`].
pub type TriggerApp<T, F> = FactorsExecutorApp<F, <T as Trigger<F>>::InstanceState>;

/// Type alias for a [`spin_factors_executor::FactorsInstanceBuilder`] specialized to a [`Trigger`].
pub type TriggerInstanceBuilder<'a, T, F> =
    FactorsInstanceBuilder<'a, F, <T as Trigger<F>>::InstanceState>;

/// Type alias for a [`spin_core::Store`] specialized to a [`Trigger`].
pub type Store<T, F> = spin_core::Store<TriggerInstanceState<T, F>>;

/// Type alias for [`spin_factors_executor::InstanceState`] specialized to a [`Trigger`].
type TriggerInstanceState<T, F> = spin_factors_executor::InstanceState<
    <F as RuntimeFactors>::InstanceState,
    <T as Trigger<F>>::InstanceState,
>;

/// A trigger for a Spin runtime.
pub trait Trigger<F: RuntimeFactors>: Sized + Send {
    /// A unique identifier for this trigger.
    const TYPE: &'static str;

    /// The specific CLI arguments for this trigger.
    type CliArgs: Args;

    /// The instance state for this trigger.
    type InstanceState: Send + 'static;

    /// Constructs a new trigger.
    fn new(cli_args: Self::CliArgs, app: &App) -> anyhow::Result<Self>;

    /// Update the [`spin_core::Config`] for this trigger.
    ///
    /// !!!Warning!!! This is unsupported; many configurations are likely to
    /// cause errors or unexpected behavior, especially in future versions.
    #[doc(hidden)]
    fn update_core_config(&mut self, config: &mut spin_core::Config) -> anyhow::Result<()> {
        let _ = config;
        Ok(())
    }

    /// An object which composes extras onto the primary component.
    /// TODO: the combination of functions and objects and traits is a bit funny and we may/should be able to streamline it.
    fn trigger_dependencies_composer() -> impl spin_factors_executor::TriggerDependenciesComposer {
        // the do-nothing unit composer
    }

    /// Update the [`Linker`] for this trigger.
    fn add_to_linker(
        &mut self,
        linker: &mut Linker<TriggerInstanceState<Self, F>>,
    ) -> anyhow::Result<()> {
        let _ = linker;
        Ok(())
    }

    /// Run this trigger.
    fn run(
        self,
        trigger_app: TriggerApp<Self, F>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Opt into cooperative CLI shutdown. Triggers that do not implement this
    /// retain the existing immediate cancellation behavior.
    fn shutdown_signal(&self) -> Option<ShutdownSignal> {
        None
    }

    /// Whether this trigger also needs a component with no matching trigger.
    /// Ordinary unused components must not be linked into this executor.
    fn should_load_untriggered_component(
        &self,
        _component: &spin_app::AppComponent<'_>,
    ) -> anyhow::Result<bool> {
        Ok(false)
    }

    /// Returns a list of host requirements supported by this trigger specifically.
    ///
    /// See [`App::ensure_needs_only`].
    fn supported_host_requirements() -> Vec<&'static str> {
        Vec::new()
    }

    /// Returns the display name for the type of this trigger. Defaults to title case.
    fn display_name() -> String {
        Self::TYPE.to_title_case()
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::ShutdownSignal;

    #[tokio::test]
    async fn shutdown_requested_before_wait_is_not_lost() {
        let signal = ShutdownSignal::default();
        signal.request();
        signal.cancelled().await;
    }

    #[tokio::test]
    async fn shutdown_wakes_every_waiter() {
        let signal = ShutdownSignal::default();
        let first = signal.clone();
        let second = signal.clone();
        let first = tokio::spawn(async move { first.cancelled().await });
        let second = tokio::spawn(async move { second.cancelled().await });
        signal.request();
        first.await.unwrap();
        second.await.unwrap();
    }
}
