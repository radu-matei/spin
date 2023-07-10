// use llm::{Arch, Model};

// wit_bindgen::generate!("http-trigger" in "../../wit/preview2");
//
// struct Component;
//
// impl inbound_http::InboundHttp for Component {
//     fn handle_request(req: inbound_http::Request) -> inbound_http::Response {
//         let model = Model {
//             arch: Arch::Llama,
//             name: "open-llama-13b-open-instruct.ggmlv3.q2_K.bin",
//         };
//         let body = req.body.expect("expected request body");
//         let prompt =
//             std::str::from_utf8(&body).expect("expected request body to be a UTF-8 string");
//
//         let res = llm::run(model, prompt).expect("cannot run LLM inference");
//         inbound_http::Response {
//             status: 200,
//             body: Some(res.into_bytes()),
//             headers: None,
//         }
//     }
// }
//

// export_reactor!(Component);
//
// fn test() {
//
// }

// wit_bindgen::generate!({
//     world: "reactor",
//     path: "../../wit/preview2",
//     macro_call_prefix: "::wit::",
//     duplicate_if_necessary,
//     macro_export
// });

use anyhow::{Context, Result};
use spin_sdk::{
    http::{Request, Response},
    http_component,
    wit::fermyon::spin::llm::{self, Arch, Format, Model},
};

/// A simple Spin HTTP component.
#[http_component]
fn hello_world(req: Request) -> Result<Response> {
    let model = Model {
        arch: Arch::Llama,
        name: "open-llama-13b-open-instruct.ggmlv3.q2_K.bin",
        format: Format::GgmlBbca,
    };
    let body = req.body().as_ref().context("expected request body")?;
    let prompt =
        std::str::from_utf8(&body).context("expected request body to be a UTF-8 string")?;
    let res = llm::run(model, prompt).context("cannot run LLM inference")?;

    Ok(http::Response::builder()
        .status(200)
        .header("foo", "bar")
        .body(Some(res.into()))?)
}
