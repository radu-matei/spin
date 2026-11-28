//! Route /<component>/<instance>/<path> to a named stateful instance.

wit_bindgen::generate!({
    path: "../../../../wit",
    world: "wasi:http/service@0.3.0",
    generate_all,
});

use exports::wasi::http0_3_0::handler::Guest;
use wasi::http0_3_0::{
    client,
    types::{ErrorCode, Request, Response, Scheme},
};

struct Router;
export!(Router);

impl Guest for Router {
    async fn handle(request: Request) -> Result<Response, ErrorCode> {
        let path = request.get_path_with_query().unwrap_or_default();
        let mut parts = path.trim_start_matches('/').splitn(3, '/');
        let component = parts.next().unwrap_or_default();
        let instance = parts.next().unwrap_or("default");
        let operation = parts.next().unwrap_or_default();
        let target = format!("/component/{component}/{instance}/{operation}");
        let method = request.get_method();
        let headers = request.get_headers();
        let (body, trailers) = Request::consume_body(request, wit_future::new(|| Ok(())).1);
        let outgoing = Request::new(headers, Some(body), trailers, None).0;
        outgoing.set_method(&method).unwrap();
        outgoing.set_scheme(Some(&Scheme::Https)).unwrap();
        outgoing.set_authority(Some("spin.alt")).unwrap();
        outgoing.set_path_with_query(Some(&target)).unwrap();
        client::send(outgoing).await
    }
}
