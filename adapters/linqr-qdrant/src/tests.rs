use super::*;
use linqr::prelude::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;

#[derive(Queryable)]
struct Entry {
    id: i64,
}

fn serve(statuses: &[u16]) -> (String, thread::JoinHandle<Vec<String>>) {
    serve_body(statuses, r#"{"result":{"points":[]}}"#)
}

fn serve_body(statuses: &[u16], body: &'static str) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    let statuses = statuses.to_vec();
    let server = thread::spawn(move || {
        let mut paths = vec![];
        for status in statuses {
            let (mut conn, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&conn);
            let mut lines = reader.by_ref().lines().map(Result::unwrap);
            paths.push(lines.next().unwrap());
            let mut len = 0;
            for header in lines.take_while(|s| !s.is_empty()) {
                if let Some((_, size)) = header.to_lowercase().split_once("content-length:") {
                    len = size.trim().parse().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; len]).unwrap();
            if status == 0 {
                continue;
            }
            write!(
                conn,
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        paths
    });
    (uri, server)
}

#[test]
fn name_is_one_path_segment() {
    let (uri, server) = serve(&[200]);
    Qdrant::connect(uri).drop_collection("a/b?x%").unwrap();
    assert!(server.join().unwrap()[0].contains("/collections/a%2Fb%3Fx%25 "));
}

#[test]
fn transient_reads_retry() {
    for status in [0, 429, 502, 503, 504] {
        let (uri, server) = serve(&[status, 200]);
        Qdrant::connect(uri)
            .collection_named::<Entry>("x")
            .all()
            .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
    }
}

#[test]
fn failed_scroll_is_fused() {
    let (uri, server) = serve(&[400]);
    let db = Qdrant::connect(uri);
    let (tpl, _) =
        linqr_store::lower_to_physical(None, Entry::plan().all().plan(), linqr::Fetch::All)
            .unwrap();
    let (plan, _) = linqr_store::vector::compile_cached_vector(&tpl);
    let mut input = db.scroll_relation("x", plan, 0, None);
    assert!(input.next().unwrap().is_err());
    server.join().unwrap();
    assert!(input.next().is_none());
}

#[test]
fn stats_recover_after_poison() {
    let db = Qdrant::connect("http://localhost");
    let inner = db.inner.clone();
    assert!(
        thread::spawn(move || {
            let _lock = inner.stats.lock().unwrap();
            panic!("poison")
        })
        .join()
        .is_err()
    );
    db.reset_scan_stats();
    assert_eq!(db.scan_stats().scrolls, 0);
}

#[test]
fn configurable_timeout_and_retry_bound() {
    let (uri, server) = serve(&[503, 503, 503]);
    let db = Qdrant::connect_with_timeout(
        uri,
        None,
        SearchMode::Exact,
        std::time::Duration::from_secs(2),
    );
    assert!(db.health_check().is_err());
    assert_eq!(server.join().unwrap().len(), 3);
}

#[test]
fn repeated_scroll_offset_is_terminal() {
    let (uri, server) = serve_body(
        &[200, 200],
        r#"{"result":{"points":[],"next_page_offset":7}}"#,
    );
    let db = Qdrant::connect(uri);
    let result = db.collection_named::<Entry>("x").all();
    assert!(
        matches!(result, Err(StorageError::Engine(e)) if e.to_string().contains("repeated page offset"))
    );
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
fn mandatory_arithmetic_requires_host_opt_in_before_http() {
    let (uri, server) = serve_body(
        &[200],
        r#"{"result":{"points":[{"payload":{"id":0}},{"payload":{"id":2}}]}}"#,
    );
    let db = Qdrant::connect(uri);
    let rows = db.collection_named::<Entry>("x");
    let result = rows.scoped(|r| r.id + 1 == 3).select(|r| r.id).all();
    assert!(matches!(result, Err(e) if e.is_refusal()));
    assert_eq!(db.scan_stats().scrolls, 0);
    let trusted = db
        .allow_host_scope_filtering()
        .collection_named::<Entry>("x");
    assert_eq!(
        trusted
            .scoped(|r| r.id + 1 == 3)
            .take(1)
            .select(|r| 4 / r.id)
            .all()
            .unwrap(),
        [2]
    );
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn scope_admission_covers_both_join_inputs_before_any_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let db = Qdrant::connect_with_timeout(
        format!("http://{}", listener.local_addr().unwrap()),
        None,
        SearchMode::Approximate { hnsw_ef: None },
        std::time::Duration::from_millis(100),
    );
    let trusted = db.allow_host_scope_filtering();
    let strict = db.collection_named::<Entry>("strict");
    let local = trusted.collection_named::<Entry>("local");
    let exact = strict.scoped(|r| r.id == 1234567);
    let inexact = strict.scoped(|r| r.id + 1 == 1234567);
    let other = local.scoped(|r| r.id == 1234567);
    for (left, right) in [
        (&exact, &inexact),
        (&inexact, &exact),
        (&other, &exact),
        (&exact, &other),
    ] {
        let joined = || left.join(right.on(|a, b| a.id == b.id)).select(|a, _| a.id);
        let err = joined().explain().unwrap_err();
        assert!(err.is_refusal());
        assert!(!err.to_string().contains("1234567"));
        assert!(joined().all().unwrap_err().is_refusal());
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn a_server_echo_cannot_reveal_a_sealed_filter_in_read_errors() {
    let (uri, server) = serve_body(
        &[400, 200],
        r#"{"filter":{"must":[{"key":"id","match":{"value":7654321}}]}}"#,
    );
    let db = Qdrant::connect(uri);
    let rows = db.collection_named::<Entry>("x");
    let visible = rows.scoped(|r| r.id == 7654321);
    let plan = visible.select(|r| r.id).explain().unwrap();
    assert!(!format!("{plan:?}").contains("7654321"));
    for context in ["HTTP 400", "scroll response"] {
        let error = visible.count().unwrap_err();
        assert!(error.to_string().contains(context));
        assert!(!format!("{error:?}").contains("7654321"));
    }
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
fn post_retries_follow_operation_even_when_the_path_changes() {
    let (uri, server) = serve(&[429, 200]);
    let db = Qdrant::connect(uri);
    db.inner
        .http
        .post_json(Operation::Read, "/points/scroll?timeout=2", &json!({}))
        .unwrap();
    let requests = server.join().unwrap();
    assert_eq!(requests[0], requests[1]);
    for status in [0, 429, 503] {
        let (uri, server) = serve(&[status, 200]);
        let db = Qdrant::connect(uri);
        assert!(
            db.inner
                .http
                .post_json(Operation::Mutation, "/mutation/query", &json!({}))
                .is_err()
        );
        db.health_check().unwrap();
        assert!(server.join().unwrap()[1].starts_with("GET /readyz "));
    }
}

#[test]
fn ambiguous_writes_and_malformed_reads_are_not_replayed() {
    let (uri, server) = serve(&[0, 0, 0, 200]);
    let db = Qdrant::connect(uri);
    assert!(db.create_collection_named::<Entry>("x").is_err());
    assert!(db.clear_named("x").is_err());
    assert!(db.drop_collection("x").is_err());
    db.health_check().unwrap();
    let requests = server.join().unwrap();
    for (request, expected) in requests.iter().zip(["PUT ", "POST ", "DELETE ", "GET "]) {
        assert!(request.starts_with(expected));
    }
    let (uri, server) = serve_body(&[200, 200], "bad json");
    let db = Qdrant::connect(uri);
    assert!(db.collection_named::<Entry>("x").count().is_err());
    db.health_check().unwrap();
    assert!(server.join().unwrap()[1].starts_with("GET /readyz "));
}

#[test]
fn timed_out_reads_retry_twice_and_writes_are_sent_once() {
    // Queue connections without responding until the client's timeout expires.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let db = Qdrant::connect_with_timeout(
        format!("http://{}", listener.local_addr().unwrap()),
        None,
        SearchMode::Exact,
        std::time::Duration::from_millis(100),
    );
    let attempts = || listener.incoming().take_while(Result::is_ok).count();
    assert!(db.health_check().is_err());
    assert_eq!(attempts(), 3);
    assert!(db.clear_named("x").is_err());
    assert_eq!(attempts(), 1);
}

#[test]
fn native_page_consumes_only_its_own_window_once() {
    #[derive(Queryable)]
    struct Doc {
        embedding: linqr::Vector<2>,
    }
    let probe = linqr::Vector::new([1.0, 0.0]);
    let query = Doc::plan()
        .order_by(|d| d.embedding.l2_distance(probe))
        .skip(1)
        .take(2);
    let (mut template, params) =
        linqr_store::lower_to_physical(None, &query, linqr::Fetch::All).unwrap();
    let (plan, _) = compile_cached_vector(&template);
    let db = Qdrant::connect("http://localhost");
    let (_, search) = db.access(&plan.relations[0], plan.search.as_ref(), &params);
    let mut search = search.unwrap();
    let original = template.clone();
    search.skip = 0;
    assert!(search.consume_window(&mut template, &params).is_err());
    assert_eq!(template, original);
    search.skip = 1;
    search.consume_window(&mut template, &params).unwrap();
    assert_eq!(template.blocks[0].window, PhysicalWindow::Unbounded);
    assert!(search.consume_window(&mut template, &params).is_err());
}
