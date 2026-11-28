//! Real-component lifecycle and SQLite integration fixture, without an SDK.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

wit_bindgen::generate!({
    path: "../../../../wit",
    world: "spin:up/stateful-http-trigger@4.1.0",
    merge_structurally_equal_types: true,
    generate_all,
});

use spin::sqlite3_1_0::sqlite::{Connection, RowResult, Value};
use wasi::{
    clocks0_3_0::monotonic_clock,
    http0_3_0::{
        client,
        types::{ErrorCode, Fields, Request, Response, Scheme},
    },
};

struct Probe;
export!(Probe);

struct State {
    db: Connection,
    id: String,
    epoch: i64,
    snapshots: Cell<i64>,
    handlers: Cell<usize>,
    writes: Cell<usize>,
}

thread_local! {
    static STATE: RefCell<Option<Rc<State>>> = const { RefCell::new(None) };
}

fn state() -> Rc<State> {
    STATE.with(|slot| {
        slot.borrow()
            .as_ref()
            .expect("initialized instance")
            .clone()
    })
}

struct Handler(Rc<State>);

impl Handler {
    fn new(state: Rc<State>) -> Self {
        state.handlers.set(state.handlers.get() + 1);
        Self(state)
    }
}

impl Drop for Handler {
    fn drop(&mut self) {
        self.0.handlers.set(self.0.handlers.get() - 1);
    }
}

impl exports::spin::stateful_component::lifecycle::Guest for Probe {
    async fn initialize(id: String) {
        monotonic_clock::wait_for(30_000_000).await;
        let db = Connection::open_async("instance-db".into()).await.unwrap();
        query(&db, "CREATE TABLE IF NOT EXISTS lifecycle (id TEXT PRIMARY KEY NOT NULL, value INTEGER NOT NULL DEFAULT 0)", vec![]).await;
        query(&db, "INSERT INTO lifecycle VALUES ('epoch', 1) ON CONFLICT(id) DO UPDATE SET value = value + 1", vec![]).await;
        let rows = query(
            &db,
            "SELECT value FROM lifecycle WHERE id = 'epoch'",
            vec![],
        )
        .await;
        let Value::Integer(epoch) = rows[0].values[0] else {
            panic!("integer epoch")
        };
        if id == "trap-initialize" {
            panic!("initialization trap after committed write");
        }
        if id == "self-initialize" {
            assert!(send("self-initialize", "").await.is_err());
        }
        // Give two instances different schemas to exercise private database isolation.
        let table = match id.as_str() {
            "a.b" => Some("only_dotted"),
            "a_b" => Some("only_underscored"),
            _ => None,
        };
        if let Some(table) = table {
            query(
                &db,
                &format!(
                    "CREATE TABLE IF NOT EXISTS {table} (id TEXT PRIMARY KEY NOT NULL, value BLOB)"
                ),
                vec![],
            )
            .await;
        }
        STATE.with(|slot| {
            *slot.borrow_mut() = Some(Rc::new(State {
                db,
                id,
                epoch,
                snapshots: Cell::new(0),
                handlers: Cell::new(0),
                writes: Cell::new(0),
            }));
        });
    }

    async fn snapshot() {
        let state = state();
        assert_eq!(
            state.handlers.get(),
            0,
            "snapshot overlapped a handler or its body"
        );
        monotonic_clock::wait_for(30_000_000).await;
        let count = state.snapshots.get() + 1;
        state.snapshots.set(count);
        query(&state.db, "INSERT INTO lifecycle VALUES ('snapshots', ?) ON CONFLICT(id) DO UPDATE SET value = excluded.value", vec![Value::Integer(count)]).await;
        if state.id == "trap-snapshot" {
            panic!("snapshot trap after committed write");
        }
        if state.id == "self-snapshot" {
            assert!(send("self-snapshot", "").await.is_err());
        }
    }
}

impl exports::wasi::http0_3_0::handler::Guest for Probe {
    async fn handle(request: Request) -> Result<Response, ErrorCode> {
        let state = state();
        let handler = Handler::new(state.clone());
        let path = request.get_path_with_query().unwrap_or_default();
        match path.as_str() {
            "/trap" => panic!("handler trap"),
            "/slow" => {
                marker(&state.db, "slow-started").await;
                monotonic_clock::wait_for(100_000_000).await;
            }
            "/slow-body" => {
                marker(&state.db, "body-started").await;
                let (mut tx, rx) = wit_stream::new();
                wit_bindgen::spawn_local(async move {
                    let _handler = handler;
                    tx.write_all(b"body-start\n".to_vec()).await;
                    monotonic_clock::wait_for(400_000_000).await;
                    marker(&state.db, "body-finished").await;
                    tx.write_all(b"body-end\n".to_vec()).await;
                });
                return Ok(
                    Response::new(Fields::new(), Some(rx), wit_future::new(|| Ok(None)).1).0,
                );
            }
            "/begin" => {
                query(&state.db, "BEGIN", vec![]).await;
                marker(&state.db, "transaction-write").await;
            }
            "/commit" => {
                query(&state.db, "COMMIT", vec![]).await;
            }
            "/call-other" => return send("callee", "").await,
            "/write" | "/write-later" => {
                let table = if state.id == "a.b" {
                    "only_dotted"
                } else {
                    "only_underscored"
                };
                let key = if path == "/write" { "first" } else { "later" };
                let prefix = if key == "later" {
                    let count = state.writes.get() + 1;
                    state.writes.set(count);
                    format!("{}-{key}-{count}-", state.id)
                } else {
                    format!("{}-{key}-", state.id)
                };
                let payload = prefix.as_bytes().repeat(8_000);
                query(&state.db, &format!("INSERT INTO {table} VALUES (?, ?) ON CONFLICT(id) DO UPDATE SET value = excluded.value"), vec![Value::Text(key.into()), Value::Blob(payload)]).await;
            }
            _ => {}
        }
        let text = format!(
            "epoch={} snapshots={}\n",
            state.epoch,
            state.snapshots.get()
        );
        drop(handler);
        let (mut tx, rx) = wit_stream::new();
        wit_bindgen::spawn_local(async move {
            tx.write_all(text.into_bytes()).await;
        });
        Ok(Response::new(Fields::new(), Some(rx), wit_future::new(|| Ok(None)).1).0)
    }
}

async fn query(db: &Connection, sql: &str, values: Vec<Value>) -> Vec<RowResult> {
    let (_, stream, complete) = db.execute_async(sql.into(), values).await.unwrap();
    let rows = stream.collect().await;
    complete.await.unwrap();
    rows
}

async fn marker(db: &Connection, id: &str) {
    query(
        db,
        "INSERT INTO lifecycle VALUES (?, 1) ON CONFLICT(id) DO UPDATE SET value = excluded.value",
        vec![Value::Text(id.into())],
    )
    .await;
}

async fn send(instance: &str, path: &str) -> Result<Response, ErrorCode> {
    let request = Request::new(Fields::new(), None, wit_future::new(|| Ok(None)).1, None).0;
    request.set_scheme(Some(&Scheme::Https)).unwrap();
    request.set_authority(Some("spin.alt")).unwrap();
    request
        .set_path_with_query(Some(&format!("/component/counter/{instance}/{path}")))
        .unwrap();
    client::send(request).await
}
