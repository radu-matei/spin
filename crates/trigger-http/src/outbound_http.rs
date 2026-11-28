use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use http::uri::Scheme;
use http_body_util::BodyExt as _;
use spin_core::async_trait;
use spin_factor_outbound_http::intercept::{self, InterceptOutcome, InterceptRequest};
use spin_factor_outbound_networking::config::allowed_hosts::{
    parse_service_chaining_target, parse_stateful_target,
};
use spin_factors::RuntimeFactors;
use spin_http::routes::RouteMatch;
use wasmtime::ToWasmtimeResult;
use wasmtime_wasi_http::p2::{HttpError, HttpResult};

use crate::HttpServer;

/// An outbound HTTP interceptor that handles service chaining and
/// stateful component requests.
pub struct OutboundHttpInterceptor<F: RuntimeFactors> {
    server: Arc<HttpServer<F>>,
    stateful_origin: Option<StatefulOrigin>,
}

struct StatefulOrigin {
    component: String,
    instance: String,
    lifecycle_active: Arc<AtomicBool>,
}

impl StatefulOrigin {
    fn rejects(&self, component: &str, instance: &str) -> bool {
        self.component == component
            && self.instance == instance
            && self.lifecycle_active.load(Ordering::Acquire)
    }
}

impl<F: RuntimeFactors> OutboundHttpInterceptor<F> {
    pub fn new(server: Arc<HttpServer<F>>) -> Self {
        Self {
            server,
            stateful_origin: None,
        }
    }

    pub(crate) fn new_stateful(
        server: Arc<HttpServer<F>>,
        component: String,
        instance: String,
        lifecycle_active: Arc<AtomicBool>,
    ) -> Self {
        Self {
            server,
            stateful_origin: Some(StatefulOrigin {
                component,
                instance,
                lifecycle_active,
            }),
        }
    }
}

const CHAINED_CLIENT_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)), 0);

#[async_trait]
impl<F: RuntimeFactors> intercept::OutboundHttpInterceptor for OutboundHttpInterceptor<F> {
    async fn intercept(&self, request: InterceptRequest) -> HttpResult<InterceptOutcome> {
        // Handle service chaining requests (*.spin.internal)
        if let Some(component_id) = parse_service_chaining_target(request.uri()) {
            let req = request.into_hyper_request();
            let path = req.uri().path().to_owned();
            let route_match = RouteMatch::synthetic(component_id, path);
            let resp = self
                .server
                .handle_trigger_route(req, route_match, Scheme::HTTP, CHAINED_CLIENT_ADDR)
                .await
                .to_wasmtime_result()
                .map_err(HttpError::trap)?;
            return Ok(InterceptOutcome::Complete(resp));
        }

        // Handle stateful component requests (spin.alt)
        if let Some((component_id, instance_id, path)) = parse_stateful_target(request.uri()) {
            if self
                .stateful_origin
                .as_ref()
                .is_some_and(|origin| origin.rejects(&component_id, &instance_id))
            {
                tracing::warn!(
                    component_id,
                    instance_id,
                    "a stateful lifecycle hook cannot call its own instance"
                );
                return Err(
                    wasmtime_wasi_http::p2::bindings::http::types::ErrorCode::HttpRequestDenied
                        .into(),
                );
            }
            let mut req = request.into_hyper_request();
            // Rewrite the request URI to the path relative to the stateful
            // component, stripping the `spin.alt/component/<cid>/<iid>`
            // addressing prefix so the guest sees the path it was called with.
            let path_and_query = match req.uri().query() {
                Some(query) => format!("{path}?{query}"),
                None => path,
            };
            let mut uri_parts = req.uri().clone().into_parts();
            uri_parts.path_and_query = Some(path_and_query.parse().map_err(HttpError::trap)?);
            *req.uri_mut() = http::Uri::from_parts(uri_parts).map_err(HttpError::trap)?;
            let resp = match self
                .server
                .handle_stateful_request(req, &component_id, &instance_id)
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    // A failed target request must not trap the calling Wasm
                    // store and cancel its unrelated concurrent requests.
                    tracing::warn!(component_id, instance_id, error = %error, "stateful request failed");
                    stateful_error_response(&error)
                }
            };
            return Ok(InterceptOutcome::Complete(resp));
        }

        Ok(InterceptOutcome::Continue(request))
    }
}

fn stateful_error_response(error: &anyhow::Error) -> http::Response<intercept::HyperBody> {
    let mut response = http::Response::new(
        http_body_util::Empty::new()
            .map_err(|never| match never {})
            .boxed_unsync(),
    );
    *response.status_mut() = if error.is::<crate::stateful::AdmissionError>() {
        http::StatusCode::SERVICE_UNAVAILABLE
    } else {
        http::StatusCode::INTERNAL_SERVER_ERROR
    };
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_failure_is_an_http_response() {
        let response = stateful_error_response(&anyhow::anyhow!("target trapped"));
        assert_eq!(response.status(), http::StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn lifecycle_rejects_only_its_own_logical_instance() {
        let active = Arc::new(AtomicBool::new(true));
        let origin = StatefulOrigin {
            component: "counter".into(),
            instance: "alice".into(),
            lifecycle_active: active.clone(),
        };
        assert!(origin.rejects("counter", "alice"));
        assert!(!origin.rejects("counter", "bob"));
        assert!(!origin.rejects("other", "alice"));
        active.store(false, Ordering::Release);
        assert!(!origin.rejects("counter", "alice"));
        active.store(true, Ordering::Release);
        assert!(origin.rejects("counter", "alice"));
    }
}
