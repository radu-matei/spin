//! Validate the stateful contract before listening.
use anyhow::{Context, Result, ensure};
use spin_factor_sqlite::{ALLOWED_DATABASES_KEY, INSTANCE_DB_LABEL, SqliteFactor};
use spin_factors::RuntimeFactors;
use spin_http::{config::HttpTriggerConfig, routes::HttpTriggerRouteConfig};
use wasmtime::{
    Engine,
    component::{
        Component,
        types::{ComponentItem, Type},
    },
};

const LIFECYCLE: &str = "spin:stateful-component/lifecycle@0.2.0";

pub(crate) fn validate<F: RuntimeFactors>(app: &crate::TriggerApp<F>) -> Result<()> {
    let mut stateful = std::collections::HashSet::new();
    for component in app.app().components() {
        let is_stateful = component
            .get_metadata(spin_locked_app::STATEFUL_KEY)?
            .unwrap_or(false);
        let labels = component
            .get_metadata(ALLOWED_DATABASES_KEY)?
            .unwrap_or_default();
        if labels.iter().any(|label| label == INSTANCE_DB_LABEL) {
            ensure!(
                is_stateful,
                "component {:?} declares private instance-db but is not stateful",
                component.id()
            );
            let sqlite = app.configured_app().app_state::<SqliteFactor>()?;
            ensure!(
                sqlite.supports_private_database(),
                "component {:?} requires private instance-db, but its configured backend does not support private instances; configure instance-db with type = \"spin\" and a local directory path",
                component.id()
            );
        }
        if is_stateful {
            stateful.insert(component.id().to_owned());
            validate_lifecycle(app.engine().as_ref(), app.get_component(component.id())?)
                .with_context(|| format!("invalid stateful component {:?}", component.id()))?;
        }
    }
    for (_, trigger) in app.app().trigger_configs::<HttpTriggerConfig>("http")? {
        if let Some(component) = &trigger.component
            && stateful.contains(component)
            && matches!(trigger.route, HttpTriggerRouteConfig::Route(_))
        {
            anyhow::bail!(
                "stateful component {component:?} has a public route without an instance identity; route through a stateless component using an instance handle instead"
            );
        }
    }
    Ok(())
}

fn validate_lifecycle(engine: &Engine, component: &Component) -> Result<()> {
    let ty = component.component_type();
    let instance = ty
        .get_export(engine, LIFECYCLE)
        .context("missing spin:stateful-component/lifecycle@0.2.0 export")?;
    let ComponentItem::ComponentInstance(instance) = instance.ty else {
        anyhow::bail!("lifecycle export must be a component instance");
    };
    for (name, has_id) in [("initialize", true), ("snapshot", false)] {
        let export = instance
            .get_export(engine, name)
            .with_context(|| format!("missing lifecycle::{name}"))?;
        let ComponentItem::ComponentFunc(function) = export.ty else {
            anyhow::bail!("lifecycle::{name} must be a function");
        };
        ensure!(
            function.async_(),
            "lifecycle::{name} must be async in lifecycle 0.2.0"
        );
        let params: Vec<_> = function.params().map(|(_, ty)| ty).collect();
        ensure!(
            (has_id && params == [Type::String]) || (!has_id && params.is_empty()),
            "lifecycle::{name} has the wrong parameters (initialize takes one string; snapshot takes none)"
        );
        ensure!(
            function.results().len() == 0,
            "lifecycle::{name} must not return a value"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate_fixture(initializer: &str, snapshot: &str) -> Result<()> {
        let mut config = wasmtime::Config::new();
        config.wasm_component_model_async(true);
        config.wasm_component_model_async_stackful(true);
        let engine = Engine::new(&config)?;
        let init_option = if initializer.starts_with("async") {
            "async"
        } else {
            ""
        };
        let snap_option = if snapshot.starts_with("async") {
            "async"
        } else {
            ""
        };
        let core_params = if initializer.contains("string") {
            "i32 i32"
        } else {
            "i32"
        };
        let component = Component::new(
            &engine,
            format!(
                r#"(component
            (core module $m
                (memory (export "memory") 1)
                (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 0)
                (func (export "initialize") (param {core_params}))
                (func (export "snapshot")))
            (core instance $m (instantiate $m))
            (func $init {initializer} (canon lift (core func $m "initialize")
                (memory (core memory $m "memory")) (realloc (core func $m "realloc")) {init_option}))
            (func $snap {snapshot} (canon lift (core func $m "snapshot")
                (memory (core memory $m "memory")) {snap_option}))
            (instance $lifecycle
                (export "initialize" (func $init))
                (export "snapshot" (func $snap)))
            (export "{LIFECYCLE}" (instance $lifecycle)))"#
            ),
        )?;
        validate_lifecycle(&engine, &component)
    }

    #[test]
    fn rejects_stale_lifecycle_before_instantiation() {
        validate_fixture("async (param \"id\" string)", "async").unwrap();
        for (init, snapshot) in [
            ("(param \"id\" string)", "async"),
            ("async (param \"id\" string)", ""),
            ("async (param \"id\" u32)", "async"),
            ("async (param \"id\" string)", "async (result string)"),
        ] {
            assert!(validate_fixture(init, snapshot).is_err());
        }
    }
}
