use linqr::prelude::*;
use linqr_qdrant::Qdrant;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;

fn qdrant_uri() -> Option<String> {
    let uri = std::env::var("LINQR_TEST_QDRANT_URI").unwrap_or_default();
    let uri = uri.trim();
    if !uri.is_empty() {
        return Some(uri.to_owned());
    }
    assert!(
        std::env::var("LINQR_REQUIRE_QDRANT").as_deref() != Ok("1"),
        "LINQR_REQUIRE_QDRANT=1 requires a non-empty LINQR_TEST_QDRANT_URI"
    );
    None
}

#[derive(Queryable, Debug, PartialEq, Clone)]
struct Number {
    n: u64,
    maybe: Option<u64>,
}

fn numbers() -> Vec<Number> {
    let max = i64::MAX as u64;
    [0, 42, max, max + 1, u64::MAX]
        .into_iter()
        .map(|n| Number {
            n,
            maybe: (n != 0).then_some(n),
        })
        .collect()
}

// Use the real payload encoder, inspect the prefilters and let the residual
// evaluator see every row. The live test also exercises server-side exclusions.
fn loopback<T: Queryable + PartialEq + std::fmt::Debug>(
    rows: &[T],
    rules: &[Rule<T>],
) -> Vec<Value> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let db = Qdrant::connect(format!("http://{}", listener.local_addr().unwrap()));
    let count = rules.len();
    let server = thread::spawn(move || {
        let mut points = Value::Null;
        let mut filters = Vec::new();
        while filters.len() < count {
            let (mut conn, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&conn);
            let mut lines = reader.by_ref().lines().map(Result::unwrap);
            let path = lines.next().unwrap();
            let mut len = 0;
            for header in lines.take_while(|s| !s.is_empty()) {
                if let Some((_, size)) = header.to_lowercase().split_once("content-length:") {
                    len = size.trim().parse().unwrap();
                }
            }
            let mut buf = vec![0; len];
            reader.read_exact(&mut buf).unwrap();
            let mut req: Value = serde_json::from_slice(&buf).unwrap_or_default();
            let reply = if path.contains("/points/scroll") {
                filters.push(req["filter"].take());
                json!({"result":{"points":points}})
            } else {
                if path.contains("/points?") {
                    points = req["points"].take();
                }
                json!({"result":true})
            }
            .to_string();
            write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
        filters
    });
    check(&db, rows, rules);
    server.join().unwrap()
}

fn check<T: Queryable + PartialEq + std::fmt::Debug>(
    db: &linqr_qdrant::QdrantDb,
    rows: &[T],
    rules: &[Rule<T>],
) {
    let name = format!("numeric_{}_{}", T::schema().entity, std::process::id());
    db.replace_named(&name, rows).unwrap();
    let source = db.collection_named::<T>(&name);
    for rule in rules {
        assert_eq!(
            source
                .query(rule.test())
                .all()
                .unwrap()
                .iter()
                .collect::<Vec<_>>(),
            rows.query(rule.test()).all().unwrap()
        );
    }
}

fn unsigned() -> Vec<Rule<Number>> {
    vec![
        Number::rule(|r| r.n == u64::MAX),
        Number::rule(|r| r.n != 42),
        Number::rule(|r| r.maybe.is_none()),
        Number::rule(|r| r.maybe.is_some()),
        Number::rule(|r| r.maybe == Some(u64::MAX)),
        Number::rule(|r| r.maybe != Some(42)),
        Number::rule(|r| r.n < 42),
        Number::rule(|r| r.n <= 42),
        Number::rule(|r| r.n > 42),
        Number::rule(|r| r.n >= 42),
    ]
}

#[test]
fn unsigned_scroll() {
    let filters = loopback(&numbers(), &unsigned());
    for filter in &filters[..6] {
        assert!(filter.to_string().contains("__linqr_u64_"), "{filter}");
    }
    assert!(filters[6..].iter().all(Value::is_null));
}

#[test]
fn unsigned_live() {
    if let Some(uri) = qdrant_uri() {
        let db = Qdrant::connect(uri);
        check(&db, &numbers(), &unsigned());
        db.drop_collection(&format!("numeric_Number_{}", std::process::id()))
            .unwrap();
    }
}

#[derive(Queryable, Debug, PartialEq)]
struct Ratio {
    id: i64,
    value: f64,
}

#[test]
fn float_filters_use_the_exact_bits_and_preserve_order() {
    let next = 1_f64.next_up();
    let rows: Vec<_> = [1., next, -0., 0., 9007199254740992.]
        .into_iter()
        .enumerate()
        .map(|(id, value)| Ratio {
            id: id as i64,
            value,
        })
        .collect();
    let rules = [
        Ratio::rule(|r| r.value == -0.0),
        Ratio::rule(|r| r.value != next),
        Ratio::rule(|r| r.value < next),
        Ratio::rule(|r| r.value <= 1.),
        Ratio::rule(|r| r.value > 1.),
        Ratio::rule(|r| r.value >= next),
    ];
    let filters = loopback(&rows, &rules);
    assert_eq!(filters[0]["must"][0]["key"], "__linqr_f64_value");
    assert_eq!(filters[0]["must"][0]["match"]["value"], "0");
    assert!(filters[1].to_string().contains(&next.to_bits().to_string()));
    assert!(filters[2..].iter().all(Value::is_null));
    if let Some(uri) = qdrant_uri() {
        let db = Qdrant::connect(uri);
        check(&db, &rows, &rules);
        db.drop_collection(&format!("numeric_Ratio_{}", std::process::id()))
            .unwrap();
    }
}

#[test]
fn create_refuses_existing_collection() {
    let Some(uri) = qdrant_uri() else {
        return;
    };
    let db = Qdrant::connect(uri);
    let name = format!("create_{}", std::process::id());
    let source = db.create_collection_named::<Number>(&name).unwrap();
    db.insert_named(&name, &numbers()).unwrap();
    let result = db.create_collection_named::<Number>(&name);
    let count = source.count().unwrap();
    db.drop_collection(&name).unwrap();
    assert!(result.is_err());
    assert_eq!(count, 5);
}

#[test]
fn insert_after_reconnect_appends() {
    let Some(uri) = qdrant_uri() else {
        return;
    };
    let name = format!("append_{}", std::process::id());
    let rows = numbers();
    let db = Qdrant::connect(&uri);
    db.insert_named(&name, &rows[..3]).unwrap();
    let other = Qdrant::connect(uri);
    other.insert_named(&name, &rows[3..4]).unwrap();
    db.insert_named(&name, &rows[4..]).unwrap();
    let got = db.collection_named::<Number>(&name).all().unwrap();
    db.drop_collection(&name).unwrap();
    assert_eq!(got, rows);
}
