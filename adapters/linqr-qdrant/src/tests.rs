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
            .select(|r| r.id)
            .all()
            .unwrap(),
        [2]
    );
    assert_eq!(server.join().unwrap().len(), 1);
}
