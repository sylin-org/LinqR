//! Exercise the real HTTP client without requiring a Qdrant installation.
use linqr::Vector;
use linqr::prelude::*;
use linqr_qdrant::Qdrant;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;

#[derive(Queryable, Debug)]
struct Point {
    id: u64,
    title: String,
    ratio: f64,
    embedding: Vector<3>,
}

#[test]
fn scroll_and_search_request_only_the_pages_and_fields_they_need() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let db = Qdrant::connect(format!("http://{}", listener.local_addr().unwrap()));
    let server = thread::spawn(move || {
        let projection = json!(["id", "__linqr_u64_id", "ratio", "__linqr_f64_ratio"]);
        for (path, offset, selector, points) in [
            ("scroll", None, json!(false), json!([{"id":1}])),
            (
                "scroll",
                None,
                projection.clone(),
                // skip(1) must not touch even a statically requested sidecar.
                json!([{"payload":{"__linqr_u64_id":"invalid"}}]),
            ),
            // Exact values must survive even when the server returns an unrelated malformed field.
            (
                "scroll",
                Some(42),
                projection,
                json!([{"payload": {
                    "id": null, "__linqr_u64_id": u64::MAX.to_string(),
                    "ratio": 1.0, "__linqr_f64_ratio": 1.25f64.to_bits().to_string(),
                    "title": 42
                }}, {}]),
            ),
            (
                "query",
                None,
                json!([
                    "id",
                    "__linqr_u64_id",
                    "ratio",
                    "__linqr_f64_ratio",
                    "embedding"
                ]),
                // The unselected arm is present in the selector and malformed.
                json!([{"payload":{"id":3, "ratio":"bad", "embedding":[1.0,0.0,0.0]}}]),
            ),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut input = BufReader::new(&stream);
            let headers: Vec<_> = input
                .by_ref()
                .lines()
                .map(Result::unwrap)
                .take_while(|s| !s.is_empty())
                .collect();
            assert!(headers[0].contains(&format!("/points/{path}")));
            let len = headers
                .iter()
                .find_map(|h| {
                    let (key, value) = h.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            let mut buf = vec![0; len];
            input.read_exact(&mut buf).unwrap();
            let req: Value = serde_json::from_slice(&buf).unwrap();
            assert_eq!(req.get("offset").and_then(Value::as_i64), offset);
            if path == "query" {
                assert_eq!(
                    req["filter"],
                    json!({"must":[{"key":"__linqr_u64_id","match":{"value":"3"}}]})
                );
            }
            assert_eq!(req["with_payload"], selector);
            assert_eq!(req["with_vector"], false);
            let data =
                json!({"result":{"points":points,"next_page_offset":offset.map_or(42, |_| 99)}})
                    .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{data}",
                data.len()
            )
            .unwrap();
        }
    });
    let points = db.collection_named::<Point>("points");
    assert_eq!(points.take(0).count().unwrap(), 0);
    assert_eq!(db.scan_stats().scrolls, 0);
    assert!(points.exists().unwrap());
    assert_eq!(db.scan_stats().scrolls, 1);
    db.reset_scan_stats();
    assert_eq!(
        points
            .skip(1)
            .take(1)
            .select(|p| (p.id, p.ratio))
            .all()
            .unwrap(),
        vec![(u64::MAX, 1.25)]
    );
    assert_eq!(db.scan_stats().scrolls, 2);
    assert_eq!(db.scan_stats().points_fetched, 3);
    let probe = Vector::new([1.0, 0.0, 0.0]);
    let top = points
        .scoped(|p| p.id == 3)
        .order_by(|p| p.embedding.l2_distance(probe))
        .take(1)
        .select(|p| (p.id, if p.id == 3 { 0.0.into() } else { p.ratio }))
        .all()
        .unwrap();
    assert_eq!(top, [(3, 0.0)]);
    assert_eq!(db.scan_stats().vector_searches, 1);
    server.join().unwrap();
}
