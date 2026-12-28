use futures_util::{Stream, StreamExt, stream};
use linqr::entity::ColumnDef;
use linqr::exec::AsyncAdapter;
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit};
use linqr::ir::{Delta, LogicalPlan, Scalar};
use linqr::prelude::*;
use linqr::query::{AsyncExecutor, Executor, Fetch, LinqSource};
use linqr::question::{Measures, Question};
use linqr::router::Router;
use linqr_codec::{Clause, Codec, CodecError, Console};
use linqr_sqlite::Sqlite;
use linqr_stream::{CompleteSnapshot, Follow, KeyedChange, KeyedError, KeyedView};
use linqr_wire::{
    AllOrError, Questions, WireDelivery, WireError, WireExecError, WireLimits, WireQuery,
};
use proptest::prelude::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Ticket {
    #[linqr(key)]
    id: u64,
    tenant_id: u64,
    open: bool,
    points: i64,
    assignee: String,
    secret_note: String,
}

struct DenySecretVeilAssignee;
impl GuardContributor<()> for DenySecretVeilAssignee {
    fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
        if col.path == ["secret_note"] {
            AccessDecision::Deny("secret_note is restricted".into())
        } else {
            AccessDecision::Abstain
        }
    }

    fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
        (col.path == ["assignee"]).then_some(|_, _| "redacted".into())
    }
}

struct DenyColumn(&'static str);
impl GuardContributor<()> for DenyColumn {
    fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
        if col.path == [self.0] {
            AccessDecision::Deny("column access revoked".into())
        } else {
            AccessDecision::Abstain
        }
    }
}

fn canonical_sorted_pairs(rows: Vec<(u64, i64)>) -> Vec<(u64, i64)> {
    let mut map = BTreeMap::new();
    for (id, pts) in rows {
        map.insert(id, pts);
    }
    map.into_iter().collect()
}

#[test]
fn one_grant_describes_and_checks_each_delivery_without_exposing_other_uses() {
    struct Roles;
    impl GuardContributor<()> for Roles {
        fn check_column(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
            let available = match col.path.as_slice() {
                ["points"] => usage == ColumnUsage::Sort,
                ["open"] => usage == ColumnUsage::Filter,
                ["id"] | ["assignee"] => usage == ColumnUsage::Project,
                _ => false,
            };
            if available {
                AccessDecision::Abstain
            } else {
                AccessDecision::Deny("private".into())
            }
        }
    }
    let permit = Permit::new(
        Ticket::rule(|t| t.tenant_id == 1),
        Guard::allow_unclassified()
            .with(Roles)
            .with(DenySecretVeilAssignee),
        (),
    );
    let answers = permit.answers(WireLimits {
        default_take: 1,
        max_take: 2,
    });
    let watch = permit.answers(AllOrError { max_rows: 1 });
    fn check<Q: Questions>(q: &Q, names: &[&str]) {
        let tool = q.describe_tool("tickets");
        let entity = &tool["inputSchema"]["x-linqr-entity"]["properties"];
        let console = Console::new("tickets", q).unwrap();
        let description = console.describe();
        let fields = &description.entities[0].columns;
        assert_eq!(
            fields.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            names
        );
        assert_eq!(fields.len(), entity.as_object().unwrap().len());
        for col in fields {
            assert_eq!(entity[&col.name]["x-linqr-usages"], json!(col.usages));
        }
        for hidden in ["secret_note", "tenant_id"] {
            assert!(!tool.to_string().contains(hidden));
            assert!(
                !serde_json::to_string(&description)
                    .unwrap()
                    .contains(hidden)
            );
        }
        assert!(console.parse("other where open=true").is_err());
        assert!(console.parse("tickets where open=true watch").is_err());
    }
    check(&permit, &["open"]);
    check(&answers, &["id", "open", "points", "assignee"]);
    check(&watch, &["id", "open", "assignee"]);
    let rules = Console::new("tickets", &permit).unwrap();
    let search = Console::new("tickets", &answers).unwrap();
    let queue = Console::new("tickets", &watch).unwrap();
    assert!(
        !queue
            .describe()
            .relational_keywords
            .iter()
            .any(|kw| kw == "sortby" || kw == "take")
    );
    assert!(
        !rules
            .describe()
            .relational_keywords
            .iter()
            .any(|kw| kw == "fields")
    );
    let row = |tenant_id| Ticket {
        id: tenant_id,
        tenant_id,
        open: true,
        points: 9,
        assignee: "Ada".into(),
        secret_note: "hidden".into(),
    };
    let rows = vec![row(2), row(1)];
    let rule = rules.parse("tickets where open=true").unwrap();
    let filter = permit
        .json(json!({"filter":{"field":"open","op":"eq","value":true}}))
        .unwrap();
    for ticket in &rows {
        assert_eq!(rule.matches(ticket).unwrap(), ticket.tenant_id == 1);
        assert_eq!(filter.matches(ticket).unwrap(), ticket.tenant_id == 1);
    }
    let select = queue
        .parse("tickets where open=true select id,assignee")
        .unwrap();
    let json = watch
        .json(json!({"filter":{"field":"open","op":"eq","value":true},
        "select":["id","assignee"]}))
        .unwrap();
    let result = rows.ask(&select).unwrap();
    assert_eq!(&result[..], &rows.ask(&json).unwrap()[..]);
    let raw = watch
        .json(r#"{"filter":{"field":"open","op":"eq","value":true},"select":["id","assignee"]}"#)
        .unwrap();
    assert_eq!(&result[..], &rows.ask(&raw).unwrap()[..]);
    for malformed in ["{", r#"{"take":1,"take":2}"#] {
        assert!(matches!(answers.json(malformed), Err(WireError::Json(_))));
    }
    assert_eq!(result[0].1, json!({"id":1,"assignee":"redacted"}));
    assert_eq!(
        select.change(None, Some(&rows[1])).unwrap(),
        Some(Delta::Entered(result[0].clone()))
    );
    let narrow = Permit::from_guard(Guard::allow_unclassified().with(DenyColumn("id")), ());
    let denied = permit.and(&narrow).answers(AllOrError { max_rows: 1 });
    check(&denied, &[]);
    assert!(
        !denied
            .describe_tool("watch")
            .to_string()
            .contains(r#""id""#)
    );
    let refusal = Console::new("tickets", &denied)
        .unwrap()
        .parse("tickets")
        .err()
        .unwrap();
    assert!(!refusal.to_string().contains("`id`"));
    assert!(denied.json(json!({})).is_err());
    for (text, value) in [
        ("tickets take 3", json!({"take":3})),
        ("tickets count take 1", json!({"terminal":"count","take":1})),
    ] {
        let raw = value.to_string();
        let failure = answers.json(value).err().unwrap();
        assert_eq!(answers.json(raw.as_str()).err().as_ref(), Some(&failure));
        assert_eq!(search.parse(text).err(), Some(CodecError::Refused(failure)));
    }
    let denied_select = json!({"select":["open"]});
    let raw_denied_select = denied_select.to_string();
    let failure = answers.json(denied_select).err().unwrap();
    assert_eq!(
        answers.json(raw_denied_select.as_str()).err().as_ref(),
        Some(&failure)
    );
    assert!(
        matches!(failure, WireError::AccessDenied(ref d) if d.field == "open" && d.usage == ColumnUsage::Project)
    );
    assert!(matches!(
        search.parse("tickets select open").err(),
        Some(CodecError::DisallowedField { ref field, clause: "select", .. }) if field == "open"
    ));
    let err = queue.parse("tickets select point").err().unwrap();
    let CodecError::UnknownField {
        valid_fields,
        suggestion,
        ..
    } = err
    else {
        panic!("{err}")
    };
    assert_eq!(valid_fields, ["id", "assignee"]);
    assert_ne!(suggestion.as_deref(), Some("points"));
    assert!(matches!(
        queue.parse("tickets take 1"),
        Err(CodecError::Refused(WireError::UnsupportedOperation {
            delivery: WireDelivery::KeyedSnapshot,
            ..
        }))
    ));
    assert!(matches!(
        rules.parse("tickets take 1"),
        Err(CodecError::Refused(WireError::UnsupportedOperation {
            delivery: WireDelivery::Rule,
            ..
        }))
    ));
}

#[tokio::test]
async fn a_catalog_and_a_prepared_answer_cannot_extend_a_revoked_grant() {
    struct Revocable(Arc<AtomicBool>);
    impl GuardContributor<()> for Revocable {
        fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
            if col.path == ["points"] && self.0.load(Ordering::SeqCst) {
                AccessDecision::Deny("internal policy detail".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }
    let revoked = Arc::new(AtomicBool::new(false));
    let guard = Guard::allow_unclassified().with(Revocable(revoked.clone()));
    let permit = Permit::<Ticket>::from_guard(guard, ());
    let answers = permit.answers(WireLimits::default());
    let console = Console::new("tickets", &answers).unwrap();
    let text = "tickets select id,points";
    let question = console.parse(text).unwrap();
    revoked.store(true, Ordering::SeqCst);

    let refusal = console.parse(text).err().unwrap();
    assert!(!refusal.to_string().contains("internal policy detail"));
    let wire = answers
        .json(json!({"select":["id", "points"]}))
        .err()
        .unwrap();
    assert_eq!(refusal, CodecError::Refused(wire));
    let reads = Arc::new(AtomicUsize::new(0));
    let source = BarrierAsyncProvider::counted(Vec::new(), reads.clone());
    assert!(matches!(
        source.ask(&question).await,
        Err(WireExecError::Wire(WireError::AccessDenied(_)))
    ));
    assert_eq!(reads.load(Ordering::SeqCst), 0);

    assert!(
        !answers
            .describe_tool("search")
            .to_string()
            .contains("points")
    );
    let rebuilt = Console::new("tickets", &answers).unwrap();
    assert!(matches!(
        rebuilt.parse(text),
        Err(CodecError::UnknownField { .. })
    ));
}

#[tokio::test]
async fn four_surface_equivalence_and_refusals_across_memory_and_sqlite() {
    let tickets = vec![
        Ticket {
            id: 42,
            tenant_id: 1,
            open: true,
            points: 8,
            assignee: "ada".into(),
            secret_note: "top-secret-a".into(),
        },
        Ticket {
            id: 43,
            tenant_id: 1,
            open: true,
            points: 13,
            assignee: "grace".into(),
            secret_note: "top-secret-b".into(),
        },
        Ticket {
            id: 41,
            tenant_id: 1,
            open: true,
            points: 5,
            assignee: "linus".into(),
            secret_note: "top-secret-c".into(),
        },
        Ticket {
            id: 99,
            tenant_id: 2,
            open: true,
            points: 34,
            assignee: "ken".into(),
            secret_note: "other-tenant".into(),
        },
    ];

    let guard = Guard::allow_unclassified().with(DenySecretVeilAssignee);
    let tenant1_permit = Permit::new(Ticket::rule(|t| t.tenant_id == 1), guard, ());

    // The tool, text and JSON all describe the same bounded question.
    use linqr_codec::WireFormat;
    use linqr_stream::Feed;
    use linqr_wire::{SelectFields, WireResponse};
    let answers = tenant1_permit.answers(WireLimits {
        default_take: 1,
        max_take: 4,
    });
    let codec = Codec::builder()
        .questions("tickets", &["t"], &answers)
        .clause(Clause::flag("watch").doc("Enable live keyed watch"))
        .build()
        .unwrap();
    let tool = answers.describe_tool("tickets");
    assert_eq!(tool["inputSchema"]["properties"]["take"]["maximum"], 4);
    assert!(!tool.to_string().contains("secret_note"));
    let text = "t orderby id asc select id, assignee take 1 page";
    let command = codec.parse(text).unwrap();
    assert_eq!(command.entity, "tickets");
    assert_eq!(codec.parse(&codec.encode(&command)).unwrap(), command);
    let json = json!({"order_by":[{"field":"id","dir":"asc"}], "select":["id","assignee"], "take":1, "page":true});
    assert_eq!(serde_json::to_value(&command.query).unwrap(), json);
    let console = Console::new("t", &answers).unwrap();
    let page = console.parse(text).unwrap();
    let answer = tickets.ask(&page).unwrap();
    assert_eq!(tickets.ask(&answers.json(json).unwrap()).unwrap(), answer);
    let args = [
        "t", "orderby", "id", "asc", "select", "id,", "assignee", "take", "1", "page",
    ];
    let cli = console.parse_tokens(&args.map(String::from)).unwrap();
    assert_eq!(tickets.ask(&cli).unwrap(), answer);
    let replay = || Feed::replay(tickets.clone());
    assert!(matches!(
        replay().ask(&page).await,
        Err(WireExecError::Source(
            linqr_stream::FeedError::UnsupportedSort
        ))
    ));
    let entries = Arc::new(AtomicUsize::new(0));
    let provider = || BarrierAsyncProvider::counted(tickets.clone(), entries.clone());
    drop(provider().ask(&page));
    assert_eq!(entries.load(Ordering::SeqCst), 0);
    assert_eq!(provider().ask(&page).await.unwrap(), answer);
    assert_eq!(entries.load(Ordering::SeqCst), 1);
    let refresh = provider().follow(stream::iter([()])).ask(&page);
    assert_eq!(entries.load(Ordering::SeqCst), 1);
    assert_eq!(
        refresh.await.unwrap().as_slice(),
        std::slice::from_ref(&answer)
    );
    assert_eq!(entries.load(Ordering::SeqCst), 3);
    let WireResponse::Page(first) = &answer else {
        panic!("page")
    };
    assert_eq!(first.items, [json!({"id":41, "assignee":"redacted"})]);
    let token = first.next_cursor.as_ref().unwrap();
    let next = codec
        .parse(&format!(
            "t orderby id select id, assignee take 1 cursor \"{token}\""
        ))
        .unwrap();
    assert_eq!(codec.parse(&codec.encode(&next)).unwrap(), next);
    let WireResponse::Page(second) = tickets.ask(&answers.compile(&next.query).unwrap()).unwrap()
    else {
        panic!("page")
    };
    assert_eq!(second.items, [json!({"id":42, "assignee":"redacted"})]);
    for format in [WireFormat::Json, WireFormat::Ndjson] {
        let mut bytes = Vec::new();
        format.write(&answer, &mut bytes).unwrap();
        assert_eq!(
            serde_json::from_slice::<WireResponse>(&bytes).unwrap(),
            answer
        );
    }
    assert_eq!(entries.load(Ordering::SeqCst), 3);
    for request in [
        json!({ "terminal": "count" }),
        json!({ "terminal": "exists" }),
        json!({ "aggregate": {"sum":{"op":"sum","field":"points"}} }),
        json!({ "group_by": ["open"], "aggregate":{"n":{"op":"count"}} }),
        json!({ "select": ["assignee"] }),
    ] {
        let question = answers.json(request).unwrap();
        assert_eq!(
            provider().ask(&question).await.unwrap(),
            tickets.ask(&question).unwrap()
        );
    }
    let names = ["assignee".to_string()];
    let masked = replay()
        .under(&tenant1_permit)
        .select_fields(&names)
        .unwrap()
        .all()
        .await
        .unwrap();
    assert_eq!(masked, vec![json!({"assignee":"redacted"}); 3]);
    assert!(codec.parse("tickets watch").is_err());
    assert!(codec.parse("tickets page page").is_err());
    assert!(codec.parse("tickets cursor").is_err());
    assert!(codec.parse("tickets cursor a cursor b").is_err());

    // 1. Unadorned Rust closure
    let plan_closure = Ticket::plan()
        .query(|t| t.open && t.points >= 8)
        .select(|t| (t.id, t.points));
    // 2. `q!` macro
    let plan_q = Ticket::plan()
        .query(q!(|t| t.open && t.points >= 8))
        .select(q!(|t| (t.id, t.points)));
    // 3. `linqr-codec` text query
    let decoded = codec
        .decode("tickets where open = true and points >= 8 select id, points watch")
        .unwrap();
    assert!(decoded.clauses.has_flag("watch"));
    assert!(decoded.clauses.reject_unhandled(&["watch"]).is_ok());
    // 4. JSON `WireQuery`
    let json_query = WireQuery::try_from(json!({
        "filter": {
            "and": [
                { "field": "open", "op": "eq", "value": true },
                { "field": "points", "op": "ge", "value": 8 }
            ]
        },
        "select": ["id", "points"]
    }))
    .unwrap();

    // Load the exact same rows into SQLite so both in-memory and relational SQL engines agree.
    let sqlite = Sqlite::in_memory().unwrap().blocking();
    let sql_table = sqlite.create_table::<Ticket>().unwrap();
    sqlite.insert(&tickets).unwrap();

    let expected = vec![(42u64, 8i64), (43u64, 13i64)];

    let mem_closure = canonical_sorted_pairs(
        plan_closure
            .on(&(&tickets).under(&tenant1_permit))
            .all()
            .unwrap(),
    );
    let mem_q =
        canonical_sorted_pairs(plan_q.on(&(&tickets).under(&tenant1_permit)).all().unwrap());
    let sql_closure = canonical_sorted_pairs(
        plan_closure
            .on(&(&sql_table).under(&tenant1_permit))
            .all()
            .unwrap(),
    );

    let watch = tenant1_permit.answers(AllOrError { max_rows: 16 });
    let keyed_codec = watch.compile(&decoded.query).unwrap();
    let keyed_json = watch.compile(&json_query).unwrap();
    let mut router = Router::new();
    let id = keyed_json.subscribe(&mut router).unwrap();
    assert!(router.route(&tickets[0]).unwrap().contains(&id));
    // Even with a valid routing hit, swapping in another row grants nothing.
    assert_eq!(keyed_json.present(&tickets[2]).unwrap(), None);
    assert_eq!(keyed_json.present(&tickets[3]).unwrap(), None);
    assert_eq!(
        keyed_json.present(&tickets[0]).unwrap().unwrap().1,
        json!({"id":42,"points":8})
    );
    let small = tenant1_permit
        .answers(AllOrError { max_rows: 1 })
        .compile(&json_query)
        .unwrap();
    assert!(matches!(
        replay().ask(&small).await,
        Err(WireExecError::Wire(WireError::SnapshotCapacityExceeded {
            max_rows: 1
        }))
    ));

    let to_pairs = |rows: linqr_wire::KeyedAnswer| {
        canonical_sorted_pairs(
            rows.into_iter()
                .map(|(_, value)| {
                    (
                        value["id"].as_u64().unwrap(),
                        value["points"].as_i64().unwrap(),
                    )
                })
                .collect(),
        )
    };

    let codec_mem = to_pairs((&tickets).ask(&keyed_codec).unwrap());
    let json_mem = to_pairs((&tickets).ask(&keyed_json).unwrap());
    let json_sql = to_pairs((&sql_table).ask(&keyed_json).unwrap());

    assert_eq!(mem_closure, expected);
    assert_eq!(mem_q, expected);
    assert_eq!(sql_closure, expected);
    assert_eq!(codec_mem, expected);
    assert_eq!(json_mem, expected);
    assert_eq!(json_sql, expected);

    // Refusals agree across surfaces:
    // - Protected field `secret_note` is denied in Rust plan, codec text, and JSON wire, and
    //   omitted from keyed discovery.
    let desc = watch.describe_tool("watch_tickets");
    assert_eq!(
        desc["inputSchema"]["x-linqr-max-rows"],
        keyed_json.max_rows()
    );
    let advertised_select = desc["inputSchema"]["properties"]["select"]["items"]["enum"]
        .as_array()
        .unwrap();
    assert!(!advertised_select.contains(&json!("secret_note")));
    assert!(advertised_select.contains(&json!("id")));

    assert!(
        (&tickets)
            .under(&tenant1_permit)
            .select(|t| (t.id, t.secret_note))
            .all()
            .is_err()
    );
    let secret_wire = WireQuery::try_from(json!({
        "select": ["id", "secret_note"]
    }))
    .unwrap();
    assert!(matches!(
        tenant1_permit.answers(AllOrError { max_rows: 16 }).compile(&secret_wire),
        Err(WireError::AccessDenied(d)) if d.field == "secret_note"
    ));

    // - Disallowed `order_by` on keyed subscription refused in both codec-decoded and JSON paths.
    let sorted_decoded = codec
        .parse("tickets where open = true order_by points desc select id, points")
        .unwrap();
    assert!(matches!(
        tenant1_permit
            .answers(AllOrError { max_rows: 16 })
            .compile(&sorted_decoded.query),
        Err(WireError::UnsupportedOperation {
            operation: "order_by",
            delivery: WireDelivery::KeyedSnapshot,
            ..
        })
    ));

    // - Unhandled host clause refused explicitly.
    let with_host_clause = codec
        .decode("tickets where open = true select id, points watch")
        .unwrap();
    assert!(with_host_clause.clauses.reject_unhandled(&[]).is_err());
}

#[tokio::test]
async fn revocation_mid_subscription_and_zero_reads_on_refused_queries() {
    let snapshots = Arc::new(Mutex::new(vec![
        vec![
            Ticket {
                id: 42,
                tenant_id: 1,
                open: true,
                points: 8,
                assignee: "ada".into(),
                secret_note: "n".into(),
            },
            Ticket {
                id: 43,
                tenant_id: 1,
                open: true,
                points: 13,
                assignee: "grace".into(),
                secret_note: "n".into(),
            },
        ],
        vec![
            Ticket {
                id: 41,
                tenant_id: 1,
                open: true,
                points: 9,
                assignee: "linus".into(),
                secret_note: "n".into(),
            },
            Ticket {
                id: 43,
                tenant_id: 1,
                open: true,
                points: 21,
                assignee: "grace".into(),
                secret_note: "n".into(),
            },
        ],
        vec![Ticket {
            id: 43,
            tenant_id: 1,
            open: true,
            points: 34,
            assignee: "grace".into(),
            secret_note: "n".into(),
        }],
    ]));

    let step = Arc::new(AtomicUsize::new(0));
    let source_reads = Arc::new(AtomicUsize::new(0));
    let revoked = Arc::new(AtomicBool::new(false));

    // Compile the `KeyedSelection` ONCE.
    let wire_q = WireQuery::try_from(json!({
        "filter": {
            "and": [
                { "field": "open", "op": "eq", "value": true },
                { "field": "points", "op": "ge", "value": 8 }
            ]
        },
        "select": ["id", "points"]
    }))
    .unwrap();
    let prepared = Arc::new(
        Permit::<Ticket>::unrestricted()
            .answers(AllOrError { max_rows: 16 })
            .compile(&wire_q)
            .unwrap(),
    );

    let (sig_tx, sig_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let sig_stream = stream::unfold(sig_rx, |mut rx| async move {
        rx.recv().await.map(|()| ((), rx))
    });

    let snaps = snapshots.clone();
    let step_c = step.clone();
    let reads_c = source_reads.clone();
    let rev_c = revoked.clone();
    let prep_c = prepared.clone();

    let mut sub = KeyedView::new(16).follow(sig_stream, move || {
        let snaps = snaps.clone();
        let step = step_c.clone();
        let reads = reads_c.clone();
        let rev = rev_c.clone();
        let prep = prep_c.clone();
        async move {
            let tenant = Permit::from(Ticket::rule(|t| t.tenant_id == 1));
            let rows_owned = {
                let idx = step.load(Ordering::SeqCst);
                snaps.lock().unwrap()[idx].clone()
            };

            let scoped = BarrierAsyncProvider::counted(rows_owned, reads).under(&tenant);
            let keyed_rows = if rev.load(Ordering::SeqCst) {
                let deny_points = Guard::allow_unclassified().with(DenyColumn("points"));
                scoped
                    .under(&deny_points.on(&()))
                    .ask(prep.as_ref())
                    .await?
            } else {
                scoped.ask(prep.as_ref()).await?
            };
            Ok::<_, WireExecError<linqr::EvalError>>(keyed_rows.snapshot(1, 1, None))
        }
    });

    // Initial baseline succeeds (read #1).
    let base = sub.next().await.unwrap().unwrap();
    assert_eq!(
        base,
        KeyedChange::Baseline(vec![
            (vec![Scalar::U64(42)], json!({ "id": 42, "points": 8 })),
            (vec![Scalar::U64(43)], json!({ "id": 43, "points": 13 })),
        ])
    );
    assert_eq!(source_reads.load(Ordering::SeqCst), 1);

    // Refresh #2 succeeds (read #2).
    step.store(1, Ordering::SeqCst);
    sig_tx.send(()).unwrap();
    let batch = sub.next().await.unwrap().unwrap();
    assert_eq!(
        batch,
        KeyedChange::Batch(vec![
            Delta::Exited((vec![Scalar::U64(42)], json!({ "id": 42, "points": 8 }))),
            Delta::Entered((vec![Scalar::U64(41)], json!({ "id": 41, "points": 9 }))),
            Delta::Modified {
                before: (vec![Scalar::U64(43)], json!({ "id": 43, "points": 13 })),
                after: (vec![Scalar::U64(43)], json!({ "id": 43, "points": 21 })),
            },
        ])
    );
    assert_eq!(source_reads.load(Ordering::SeqCst), 2);

    // Revoke `points` mid-subscription: the third ask must fail before entering the provider.
    step.store(2, Ordering::SeqCst);
    revoked.store(true, Ordering::SeqCst);
    sig_tx.send(()).unwrap();
    let err = sub.next().await.unwrap();
    assert!(matches!(
        err,
        Err(KeyedError::Source(WireExecError::Wire(WireError::AccessDenied(d))))
            if d.field == "points"
    ));
    assert_eq!(
        source_reads.load(Ordering::SeqCst),
        2,
        "revoked refresh must refuse without reading the source"
    );
    assert_eq!(sub.next().await, None);
}

#[test]
fn mutation_checks_catch_dropped_operator_false_exit_and_hidden_leak() {
    let rows = vec![
        Ticket {
            id: 1,
            tenant_id: 1,
            open: true,
            points: 10,
            assignee: "ada".into(),
            secret_note: "s".into(),
        },
        Ticket {
            id: 2,
            tenant_id: 1,
            open: true,
            points: 20,
            assignee: "grace".into(),
            secret_note: "s".into(),
        },
        Ticket {
            id: 3,
            tenant_id: 1,
            open: true,
            points: 30,
            assignee: "linus".into(),
            secret_note: "s".into(),
        },
    ];

    // 1. Dropped operator mutation check: `count` + `take` MUST refuse, never silently return 3.
    let bad_count = WireQuery::try_from(json!({
        "terminal": "count",
        "take": 1
    }))
    .unwrap();
    assert!(matches!(
        Permit::<Ticket>::unrestricted()
            .answers(WireLimits::default())
            .compile(&bad_count),
        Err(WireError::UnsupportedOperation {
            operation: "take",
            delivery: WireDelivery::Answer,
            ..
        })
    ));

    // 2. False-deletion after cap overflow check: `KeyedSelection` with `max_rows = 2` on 3 rows
    //    MUST fail with `SnapshotCapacityExceeded` rather than truncating to 2 rows (which would
    //    have caused `Changes` to emit a false `Delta::Exited` for ticket 3!).
    let keyed = Permit::<Ticket>::unrestricted()
        .answers(AllOrError { max_rows: 2 })
        .compile(&WireQuery::try_from(json!({ "select": ["id", "points"] })).unwrap())
        .unwrap();
    assert!(matches!(
        (&rows).ask(&keyed),
        Err(WireExecError::Wire(WireError::SnapshotCapacityExceeded {
            max_rows: 2
        }))
    ));

    // 3. Hidden-field change check: mutating `assignee` (not in `select`) produces zero deltas.
    let mut rows_hidden_change = rows.clone();
    rows_hidden_change[0].assignee = "changed-hidden-owner".into();
    let keyed_big = Permit::<Ticket>::unrestricted()
        .answers(AllOrError { max_rows: 8 })
        .compile(&WireQuery::try_from(json!({ "select": ["id", "points"] })).unwrap())
        .unwrap();
    let snap1 = (&rows).ask(&keyed_big).unwrap();
    let snap2 = (&rows_hidden_change).ask(&keyed_big).unwrap();
    let mut view = KeyedView::new(8);
    view.reset(snap1.snapshot(1, 1, None)).unwrap();
    assert!(
        view.refresh(snap2.snapshot(1, 1, None)).unwrap().is_none(),
        "hidden-field mutation must not emit a batch"
    );

    // 4. Independent oracle sensitivity checks via deliberate fault injection:
    //    Prove our verification oracle actively FAILS on every sabotage class!
    fn check_oracle_invariant(
        expected_snapshots: &[BTreeMap<u64, i64>],
        delivered: &[(u64, KeyedChange<u64, i64>)],
        revoked_gens: &[u64],
    ) -> Result<(), &'static str> {
        let mut view = BTreeMap::new();
        let mut expected_distinct: Vec<&BTreeMap<u64, i64>> = Vec::new();
        for snap in expected_snapshots {
            if expected_distinct.last().copied() != Some(snap) {
                expected_distinct.push(snap);
            }
        }
        if delivered.len() != expected_distinct.len() {
            return Err("delivery count diverged from visible snapshot transitions");
        }
        for ((generation, change), expected) in delivered.iter().zip(expected_distinct.iter()) {
            if revoked_gens.contains(generation) {
                return Err("stale revoked generation delivered to consumer");
            }
            if matches!(change, KeyedChange::Batch(deltas) if deltas.is_empty()) {
                return Err("empty batch emitted");
            }
            change.apply(&mut view);
            if &view != *expected {
                return Err("reconstructed state diverged from oracle");
            }
        }
        Ok(())
    }

    let snap_a = BTreeMap::from([(1u64, 10i64), (2, 20)]);
    let snap_b = BTreeMap::from([(1u64, 10i64), (2, 20), (3, 30)]);

    // Healthy baseline + enter passes oracle.
    let good = vec![
        (1, KeyedChange::Baseline(vec![(1, 10), (2, 20)])),
        (1, KeyedChange::Batch(vec![Delta::Entered((3, 30))])),
    ];
    assert_eq!(
        check_oracle_invariant(&[snap_a.clone(), snap_b.clone()], &good, &[]),
        Ok(())
    );

    // Fault A: Dropped operator (wrong visible snapshot delivered: omitted filter/stage).
    let dropped_op = vec![
        (1, KeyedChange::Baseline(vec![(1, 10), (2, 20), (99, 99)])),
        (1, KeyedChange::Batch(vec![Delta::Entered((3, 30))])),
    ];
    assert_eq!(
        check_oracle_invariant(&[snap_a.clone(), snap_b.clone()], &dropped_op, &[]),
        Err("reconstructed state diverged from oracle")
    );

    // Fault B: Truncation emitting a false exit on cap overflow (row 2 dropped falsely).
    let false_exit = vec![
        (1, KeyedChange::Baseline(vec![(1, 10), (2, 20)])),
        (
            1,
            KeyedChange::Batch(vec![Delta::Exited((2, 20)), Delta::Entered((3, 30))]),
        ),
    ];
    assert_eq!(
        check_oracle_invariant(&[snap_a.clone(), snap_b.clone()], &false_exit, &[]),
        Err("reconstructed state diverged from oracle")
    );

    // Fault C: Hidden-field leak emitting an extra batch when visible state is unchanged.
    let hidden_leak = vec![
        (1, KeyedChange::Baseline(vec![(1, 10), (2, 20)])),
        (
            1,
            KeyedChange::Batch(vec![Delta::Modified {
                before: (1, 10),
                after: (1, 10),
            }]),
        ),
    ];
    assert_eq!(
        check_oracle_invariant(&[snap_a.clone(), snap_a.clone()], &hidden_leak, &[]),
        Err("delivery count diverged from visible snapshot transitions")
    );

    // Fault D: Stale batch from revoked generation 1 delivered after revocation.
    assert_eq!(
        check_oracle_invariant(&[snap_a, snap_b], &good, &[1]),
        Err("stale revoked generation delivered to consumer")
    );
}

struct DropFlag(Arc<AtomicBool>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

type ProviderGate = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
    Arc<AtomicBool>,
);

/// Pause inside the provider to test cancellation after the first read starts.
#[derive(Clone)]
struct BarrierAsyncProvider {
    rows: Vec<Ticket>,
    scope: linqr::Rule<Ticket>,
    entries: Arc<AtomicUsize>,
    completions: Arc<AtomicUsize>,
    gate: Arc<Mutex<Option<ProviderGate>>>,
}

impl BarrierAsyncProvider {
    fn counted(rows: Vec<Ticket>, entries: Arc<AtomicUsize>) -> Self {
        Self {
            rows,
            entries,
            scope: Ticket::rule(|_| true),
            completions: Arc::default(),
            gate: Arc::default(),
        }
    }
}

impl linqr::scoped::OneShotSource for BarrierAsyncProvider {}

impl LinqSource for BarrierAsyncProvider {
    type Entity = Ticket;
    type Family = AsyncAdapter;
}

impl linqr::ScopeExt for BarrierAsyncProvider {
    type Scoped = Self;
    fn seal(self, filter: &linqr::Rule<Ticket>) -> Self {
        linqr::scoped::NarrowScope::narrow(self, filter)
    }
}

impl linqr::scoped::NarrowScope for BarrierAsyncProvider {
    type Entity = Ticket;
    type OwnedSource = Self;
    fn narrow(mut self, filter: &linqr::Rule<Ticket>) -> Self {
        self.scope = self.scope.then(filter);
        self
    }
    fn into_owned_source(self) -> Self {
        self
    }
}

impl AsyncExecutor for BarrierAsyncProvider {
    type Error = linqr::EvalError;
    type FetchFuture<Out: linqr::FromRow> =
        Pin<Box<dyn Future<Output = Result<Vec<Out>, linqr::EvalError>> + Send>>;
    type CountFuture = Pin<Box<dyn Future<Output = Result<usize, linqr::EvalError>> + Send>>;
    type AggregateFuture<Out: linqr::FromRow> =
        Pin<Box<dyn Future<Output = Result<Out, linqr::EvalError>> + Send>>;

    fn fetch_async<Out: linqr::FromRow>(
        self,
        plan: LogicalPlan<Ticket>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        Box::pin(async move {
            self.entries.fetch_add(1, Ordering::SeqCst);
            let gate = self.gate.lock().unwrap().take();
            let _drop_guard = if let Some((entered_tx, gate_rx, dropped)) = gate {
                let _ = entered_tx.send(());
                let guard = DropFlag(dropped);
                let _ = gate_rx.await;
                Some(guard)
            } else {
                None
            };
            self.completions.fetch_add(1, Ordering::SeqCst);
            let scoped = (&self.rows).under(&self.scope);
            (&scoped).exec_fetch(&plan, fetch)
        })
    }

    fn count_async(self, plan: LogicalPlan<Ticket>) -> Self::CountFuture {
        Box::pin(async move {
            self.entries.fetch_add(1, Ordering::SeqCst);
            let scoped = (&self.rows).under(&self.scope);
            (&scoped).exec_count(&plan)
        })
    }

    fn aggregate_async<Out: linqr::FromRow>(
        self,
        question: Question<Ticket, Measures<Out>>,
    ) -> Self::AggregateFuture<Out> {
        Box::pin(async move {
            self.entries.fetch_add(1, Ordering::SeqCst);
            let scoped = (&self.rows).under(&self.scope);
            (&scoped).exec_aggregate(&question)
        })
    }
}

#[tokio::test]
async fn deterministic_revocation_races_mid_pending_read_and_in_hand_delivery() {
    use futures_util::FutureExt;
    struct DeliveryHost {
        active_gen: Arc<AtomicU64>,
        queue: VecDeque<(u64, KeyedChange<Vec<Scalar>, Value>)>,
        consumer_view: BTreeMap<Vec<Scalar>, Value>,
        delivered: Vec<(u64, KeyedChange<Vec<Scalar>, Value>)>,
    }

    impl DeliveryHost {
        fn new(initial_gen: u64) -> Self {
            Self {
                active_gen: Arc::new(AtomicU64::new(initial_gen)),
                queue: VecDeque::new(),
                consumer_view: BTreeMap::new(),
                delivered: Vec::new(),
            }
        }

        fn revoke(&mut self) {
            self.active_gen.store(0, Ordering::SeqCst);
            self.queue.clear();
            self.consumer_view.clear();
        }

        fn reauthorize(&mut self, next_gen: u64) {
            self.active_gen.store(next_gen, Ordering::SeqCst);
        }

        fn deliver(
            &mut self,
            item_gen: u64,
            change: KeyedChange<Vec<Scalar>, Value>,
            enforce_generation: bool,
        ) -> bool {
            if enforce_generation && item_gen != self.active_gen.load(Ordering::SeqCst) {
                return false;
            }
            change.apply(&mut self.consumer_view);
            self.delivered.push((item_gen, change));
            true
        }
    }

    let wire_q = WireQuery::try_from(json!({
        "filter": { "field": "open", "op": "eq", "value": true },
        "select": ["id", "points"]
    }))
    .unwrap();
    let prepared = Arc::new(
        Permit::<Ticket>::unrestricted()
            .answers(AllOrError { max_rows: 16 })
            .compile(&wire_q)
            .unwrap(),
    );
    let snap0 = vec![Ticket {
        id: 42,
        tenant_id: 1,
        open: true,
        points: 8,
        assignee: "ada".into(),
        secret_note: "s".into(),
    }];
    let snap1 = vec![Ticket {
        id: 42,
        tenant_id: 1,
        open: true,
        points: 21,
        assignee: "ada".into(),
        secret_note: "s".into(),
    }];

    // --- Race 1: Revoke generation A while an async provider read is actively running ---
    let mut host = DeliveryHost::new(1);
    let provider_entries = Arc::new(AtomicUsize::new(0));
    let provider_completions = Arc::new(AtomicUsize::new(0));
    let provider_future_dropped = Arc::new(AtomicBool::new(false));
    let (entered_tx, mut entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let gate_slot = Arc::new(Mutex::new(Some((
        entered_tx,
        gate_rx,
        provider_future_dropped.clone(),
    ))));
    let (sig_tx, sig_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let sig_stream = stream::unfold(sig_rx, |mut rx| async move {
        rx.recv().await.map(|()| ((), rx))
    });

    let prep_c = prepared.clone();
    let entries_c = provider_entries.clone();
    let comp_c = provider_completions.clone();
    let gate_c = gate_slot.clone();
    let s0 = snap0.clone();
    let s1 = snap1.clone();
    let call_idx = Arc::new(AtomicUsize::new(0));
    let ci = call_idx.clone();

    let mut sub_a = KeyedView::new(16).follow(sig_stream, move || {
        let n = ci.fetch_add(1, Ordering::SeqCst);
        let prep = prep_c.clone();
        let provider = BarrierAsyncProvider {
            rows: if n == 0 { s0.clone() } else { s1.clone() },
            scope: linqr::Rule::empty(),
            entries: entries_c.clone(),
            completions: comp_c.clone(),
            gate: if n == 1 {
                gate_c.clone()
            } else {
                Arc::new(Mutex::new(None))
            },
        };
        async move {
            let keyed_rows = provider.ask(prep.as_ref()).await.unwrap();
            Ok::<_, ()>(keyed_rows.snapshot(1, 1, None))
        }
    });

    // Deliver generation-1 baseline (provider entered and completed once).
    let base_a = sub_a.next().await.unwrap().unwrap();
    assert!(host.deliver(1, base_a, true));
    assert_eq!(provider_entries.load(Ordering::SeqCst), 1);
    assert_eq!(provider_completions.load(Ordering::SeqCst), 1);

    // Trigger refresh #2: poll until execution has PASSED bind() and ENTERED `fetch_async`!
    sig_tx.send(()).unwrap();
    assert!(sub_a.next().now_or_never().is_none());
    assert!(
        entered_rx.try_recv().is_ok(),
        "refresh #2 must have already entered the async provider before revocation"
    );
    assert_eq!(provider_entries.load(Ordering::SeqCst), 2);
    assert_eq!(provider_completions.load(Ordering::SeqCst), 1);
    assert!(!provider_future_dropped.load(Ordering::SeqCst));

    // Revoke generation 1 while the async provider read is actively suspended in `fetch_async`:
    host.revoke();
    drop(sub_a);
    assert!(
        provider_future_dropped.load(Ordering::SeqCst),
        "revoking must immediately cancel/drop the running async provider future"
    );
    // Opening the barrier afterward cannot complete the cancelled provider read or publish anything.
    let _ = gate_tx.send(());
    assert_eq!(provider_completions.load(Ordering::SeqCst), 1);
    let late_payload = KeyedChange::Batch(vec![Delta::Modified {
        before: (vec![Scalar::U64(42)], json!({ "id": 42, "points": 8 })),
        after: (vec![Scalar::U64(42)], json!({ "id": 42, "points": 21 })),
    }]);
    assert!(
        !host.deliver(1, late_payload.clone(), true),
        "delivery boundary must reject late gen-1 batch after revocation"
    );
    assert!(host.consumer_view.is_empty());

    // Rebind under fresh authorized generation 2 with UNCHANGED visible rows -> fresh Baseline!
    host.reauthorize(2);
    let prep_b = prepared.clone();
    let entries_b = provider_entries.clone();
    let comp_b = provider_completions.clone();
    let s0_b = snap0.clone();
    let mut sub_b = KeyedView::new(16).follow(stream::empty::<()>(), move || {
        let prep = prep_b.clone();
        let provider = BarrierAsyncProvider {
            rows: s0_b.clone(),
            scope: linqr::Rule::empty(),
            entries: entries_b.clone(),
            completions: comp_b.clone(),
            gate: Arc::new(Mutex::new(None)),
        };
        async move {
            let keyed_rows = provider.ask(prep.as_ref()).await.unwrap();
            Ok::<_, ()>(keyed_rows.snapshot(1, 2, None))
        }
    });
    let base_b = sub_b.next().await.unwrap().unwrap();
    assert!(
        base_b.is_baseline(),
        "rebind after revocation must deliver a fresh Baseline even if rows are unchanged"
    );
    assert!(host.deliver(2, base_b, true));
    assert_eq!(host.consumer_view.len(), 1);
    assert_eq!(provider_entries.load(Ordering::SeqCst), 3);
    assert_eq!(provider_completions.load(Ordering::SeqCst), 2);

    // --- Race 2: Batch already left the outbound queue (held in-hand) before revocation ---
    let mut host2 = DeliveryHost::new(1);
    let base = KeyedChange::Baseline(vec![(
        vec![Scalar::U64(42)],
        json!({ "id": 42, "points": 8 }),
    )]);
    assert!(host2.deliver(1, base, true));
    host2.queue.push_back((1, late_payload.clone()));
    // Pop the item OUT of the queue so queue-clearing alone cannot stop delivery!
    let (in_hand_gen, in_hand_batch) = host2.queue.pop_front().unwrap();
    assert!(host2.queue.is_empty());

    // Revoke generation 1 while `in_hand_batch` is poised at the delivery boundary.
    host2.revoke();
    assert!(
        !host2.deliver(in_hand_gen, in_hand_batch.clone(), true),
        "delivery-boundary generation check must reject an already-dequeued batch"
    );
    assert!(host2.consumer_view.is_empty());

    // Faulty delivery path (test-only: skipping the delivery-boundary check) leaks stale gen-1 -> caught!
    assert!(host2.deliver(in_hand_gen, in_hand_batch, false));
    assert!(
        host2.delivered.last().unwrap().0 == 1 && host2.active_gen.load(Ordering::SeqCst) == 0,
        "faulty delivery path leaked revoked gen-1 item and is caught by the oracle"
    );
}

fn arb_snapshot() -> impl Strategy<Value = Vec<Ticket>> {
    // Generate unique ticket IDs 1..=12 with random tenant, open flag, points, and hidden assignee.
    prop::collection::btree_map(
        1u64..=12,
        (1u64..=2, any::<bool>(), 0i64..=25, 0u8..=4),
        0..=10,
    )
    .prop_map(|entries| {
        entries
            .into_iter()
            .map(|(id, (tenant_id, open, points, owner))| Ticket {
                id,
                tenant_id,
                open,
                points,
                assignee: format!("owner-{owner}"),
                secret_note: format!("secret-{id}"),
            })
            .collect()
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn proptest_keyed_reconciliation_matches_oracle_across_typed_wire_and_codec(
        history in prop::collection::vec(arb_snapshot(), 1..=6),
        threshold in 0i64..=20,
        max_rows in 0usize..=10,
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        rt.block_on(async move {
            let permit = Permit::from(Ticket::rule(|t| t.tenant_id == 1));
            let watch = permit.answers(AllOrError { max_rows });
            let console = Console::new("tickets", &watch).unwrap();
            let text_cmd = format!("tickets where open = true and points >= {threshold} select id, points");
            let keyed = console.parse(&text_cmd).unwrap();

            let typed_plan = Ticket::plan()
                .query(|t| t.open && t.points >= threshold)
                .select(|t| (t.id, t.points));

            // Compute plain-Rust oracle snapshots and first overflow index (if any).
            let oracle_maps: Vec<BTreeMap<u64, i64>> = history
                .iter()
                .map(|snap| {
                    snap.iter()
                        .filter(|t| t.tenant_id == 1 && t.open && t.points >= threshold)
                        .map(|t| (t.id, t.points))
                        .collect()
                })
                .collect();
            let first_overflow = oracle_maps.iter().position(|m| m.len() > max_rows);

            // 1. Keyed stream via `linqr-codec` -> `permit.answers(AllOrError { max_rows }).compile`.
            type SnapshotError = WireExecError<linqr::EvalError>;
            let wire_snaps: Vec<Result<CompleteSnapshot<Vec<Scalar>, Value>, SnapshotError>> =
                history
                    .iter()
                    .map(|snap| {
                        snap.ask(&keyed).map(|rows| {
                            rows.snapshot(1, 1, None)
                        })
                    })
                    .collect();
            let mut wire_stream = KeyedView::new(max_rows).snapshots(stream::iter(wire_snaps));

            // 2. Keyed stream via typed `Plan` with `max_rows + 1` completeness probe.
            let typed_identity = linqr_stream::SnapshotIdentity::new(1, 1);
            let typed_snaps: Vec<Result<CompleteSnapshot<u64, i64>, linqr::guard::GuardedError<linqr::EvalError>>> =
                history
                    .iter()
                    .map(|snap| {
                        typed_plan.on(&snap.under(&permit))
                            .take(max_rows.saturating_add(1))
                            .all()
                            .map(|rows| typed_identity.assert_complete(rows,None))
                    })
                    .collect();
            let mut typed_stream = KeyedView::new(max_rows).snapshots(stream::iter(typed_snaps));

            // Compute expected visible deliveries for the entire valid prefix (or all snapshots
            // if none overflow).
            let valid_len = first_overflow.unwrap_or(oracle_maps.len());
            let mut expected_prefix: Vec<BTreeMap<u64, i64>> = Vec::new();
            for map in &oracle_maps[..valid_len] {
                if expected_prefix.last() != Some(map) {
                    expected_prefix.push(map.clone());
                }
            }

            let mut typed_state: BTreeMap<u64, i64> = BTreeMap::new();
            let mut wire_state: BTreeMap<Vec<Scalar>, Value> = BTreeMap::new();

            // Consume the valid prefix incrementally and check every structural & oracle invariant.
            for (delivery_idx, expected) in expected_prefix.iter().enumerate() {
                let tc = typed_stream
                    .next()
                    .await
                    .expect("expected valid prefix item from typed stream")
                    .expect("valid prefix item must succeed on typed stream");
                let wc = wire_stream
                    .next()
                    .await
                    .expect("expected valid prefix item from wire stream")
                    .expect("valid prefix item must succeed on wire stream");

                if delivery_idx == 0 {
                    prop_assert!(tc.is_baseline());
                    prop_assert!(wc.is_baseline());
                } else {
                    prop_assert!(tc.is_batch());
                    prop_assert!(wc.is_batch());
                }

                if let KeyedChange::Batch(deltas) = &tc {
                    prop_assert!(!deltas.is_empty());
                    let mut seen_non_exit = false;
                    let mut last_exit_key: Option<u64> = None;
                    let mut last_upsert_key: Option<u64> = None;
                    for d in deltas {
                        match d {
                            Delta::Exited((k, _)) => {
                                prop_assert!(!seen_non_exit, "exits must precede entries/modifications");
                                if let Some(prev) = last_exit_key {
                                    prop_assert!(prev < *k);
                                }
                                last_exit_key = Some(*k);
                            }
                            Delta::Entered((k, _)) | Delta::Modified { after: (k, _), .. } => {
                                seen_non_exit = true;
                                if let Some(prev) = last_upsert_key {
                                    prop_assert!(prev < *k);
                                }
                                last_upsert_key = Some(*k);
                            }
                        }
                    }
                }

                tc.apply(&mut typed_state);
                wc.apply(&mut wire_state);
                prop_assert_eq!(&typed_state, expected);

                let wire_as_typed: BTreeMap<u64, i64> = wire_state
                    .iter()
                    .map(|(k, v)| {
                        (
                            match &k[0] {
                                Scalar::U64(id) => *id,
                                other => panic!("unexpected key scalar {other:?}"),
                            },
                            v["points"].as_i64().unwrap(),
                        )
                    })
                    .collect();
                prop_assert_eq!(&wire_as_typed, expected);
            }

            // On overflow: the VERY NEXT item must be the exact capacity error (zero partial batch,
            // zero false exits), followed immediately by stream termination (`None`).
            // Without overflow: both streams must terminate cleanly (`None`).
            match first_overflow {
                Some(_) => {
                    let wire_err = wire_stream.next().await;
                    let wire_overflow = matches!(
                        wire_err,
                        Some(Err(KeyedError::Source(WireExecError::Wire(
                            WireError::SnapshotCapacityExceeded { max_rows: m }
                        )))) if m == max_rows
                    );
                    prop_assert!(wire_overflow, "expected immediate overflow error on wire stream, got {:?}", wire_err);
                    prop_assert_eq!(
                        typed_stream.next().await,
                        Some(Err(KeyedError::CapacityExceeded { max_rows }))
                    );
                    // Must terminate cleanly with zero further deliveries after the error.
                    prop_assert!(wire_stream.next().await.is_none());
                    prop_assert!(typed_stream.next().await.is_none());
                }
                None => {
                    prop_assert!(wire_stream.next().await.is_none());
                    prop_assert!(typed_stream.next().await.is_none());
                }
            }
            Ok(())
        })?;
    }
}

#[tokio::test]
async fn m4_shared_sample_hub_reduces_reads_isolates_grants_and_tears_down_on_last_drop() {
    use std::sync::Weak;

    struct HubInner {
        cached: Mutex<Option<(u64, Arc<Vec<Ticket>>)>>,
    }

    let slot: Arc<Mutex<Weak<HubInner>>> = Arc::new(Mutex::new(Weak::new()));
    let subscribe_hub = {
        let slot = Arc::clone(&slot);
        move || {
            let mut g = slot.lock().unwrap();
            if let Some(existing) = g.upgrade() {
                existing
            } else {
                let created = Arc::new(HubInner {
                    cached: Mutex::new(None),
                });
                *g = Arc::downgrade(&created);
                created
            }
        }
    };

    let snapshots = Arc::new(Mutex::new((
        0u64,
        vec![
            Ticket {
                id: 1,
                tenant_id: 1,
                open: true,
                points: 10,
                assignee: "ada".into(),
                secret_note: "s1".into(),
            },
            Ticket {
                id: 2,
                tenant_id: 2,
                open: true,
                points: 12,
                assignee: "grace".into(),
                secret_note: "s2".into(),
            },
        ],
    )));
    let reads = Arc::new(AtomicUsize::new(0));

    let wq: WireQuery = serde_json::from_value(json!({
        "filter": { "field": "open", "op": "eq", "value": true },
        "select": ["id", "points", "assignee"]
    }))
    .unwrap();

    // Subscriber A: tenant 1, assignee unveiled.
    let permit_a = Permit::from(Ticket::rule(|t| t.tenant_id == 1));
    let sel_a = Arc::new(
        permit_a
            .answers(AllOrError { max_rows: 16 })
            .compile(&wq)
            .unwrap(),
    );
    // Subscriber B: tenant 2, assignee veiled (`redacted`).
    let guard_b = Guard::allow_unclassified().with(DenySecretVeilAssignee);
    let permit_b = Permit::new(Ticket::rule(|t| t.tenant_id == 2), guard_b, ());
    let sel_b = Arc::new(
        permit_b
            .answers(AllOrError { max_rows: 16 })
            .compile(&wq)
            .unwrap(),
    );

    let sig_a = Arc::new(Mutex::new(std::collections::VecDeque::<()>::new()));
    let sig_b = Arc::new(Mutex::new(std::collections::VecDeque::<()>::new()));
    let make_stream = |sel: Arc<linqr_wire::KeyedSelection<Ticket>>,
                       sig_q: Arc<Mutex<std::collections::VecDeque<()>>>| {
        let hub = subscribe_hub();
        let snaps = Arc::clone(&snapshots);
        let reads = Arc::clone(&reads);
        let signals = stream::poll_fn(move |_| {
            if let Some(()) = sig_q.lock().unwrap().pop_front() {
                std::task::Poll::Ready(Some(()))
            } else {
                std::task::Poll::Pending
            }
        });
        KeyedView::new(16).follow(signals, move || {
            let sel = Arc::clone(&sel);
            let hub = Arc::clone(&hub);
            let snaps = Arc::clone(&snaps);
            let reads = Arc::clone(&reads);
            async move {
                let rev = snaps.lock().unwrap().0;
                let sample = {
                    let mut c = hub.cached.lock().unwrap();
                    if let Some((r, s)) = c.as_ref() {
                        if *r == rev {
                            Arc::clone(s)
                        } else {
                            reads.fetch_add(1, Ordering::SeqCst);
                            let fresh = Arc::new(snaps.lock().unwrap().1.clone());
                            *c = Some((rev, Arc::clone(&fresh)));
                            fresh
                        }
                    } else {
                        reads.fetch_add(1, Ordering::SeqCst);
                        let fresh = Arc::new(snaps.lock().unwrap().1.clone());
                        *c = Some((rev, Arc::clone(&fresh)));
                        fresh
                    }
                };
                let rows = sample.as_slice().ask(sel.as_ref())?;
                Ok::<_, WireExecError<EvalError>>(rows.snapshot(1, 1, Some(rev)))
            }
        })
    };

    let mut sa = make_stream(sel_a, Arc::clone(&sig_a));
    let mut sb = make_stream(sel_b, Arc::clone(&sig_b));
    assert!(slot.lock().unwrap().upgrade().is_some());

    // Baseline: both subscribers share ONE source read (`reads == 1`) with distinct grants.
    let ba = sa.next().await.unwrap().unwrap();
    let bb = sb.next().await.unwrap().unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert_eq!(
        ba,
        KeyedChange::Baseline(vec![(
            vec![Scalar::U64(1)],
            json!({ "id": 1, "points": 10, "assignee": "ada" })
        )])
    );
    assert_eq!(
        bb,
        KeyedChange::Baseline(vec![(
            vec![Scalar::U64(2)],
            json!({ "id": 2, "points": 12, "assignee": "redacted" })
        )])
    );

    // Update snapshot at rev 1: still ONE shared read for both subscribers.
    {
        let mut g = snapshots.lock().unwrap();
        g.0 = 1;
        g.1[0].points = 15;
        g.1[1].assignee = "linus".into(); // veiled for B -> suppressed!
    }
    sig_a.lock().unwrap().push_back(());
    sig_b.lock().unwrap().push_back(());
    let ua = sa.next().await.unwrap().unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    assert!(matches!(ua, KeyedChange::Batch(ref d) if d.len() == 1));
    // B's visible output is unchanged (assignee veiled to "redacted"), so polling yields Pending.
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    assert!(std::pin::Pin::new(&mut sb).poll_next(&mut cx).is_pending());
    assert_eq!(reads.load(Ordering::SeqCst), 2);

    // Last-subscriber teardown: dropping A keeps hub alive; dropping B frees the shared sample.
    drop(sa);
    assert!(slot.lock().unwrap().upgrade().is_some());
    drop(sb);
    assert!(
        slot.lock().unwrap().upgrade().is_none(),
        "shared sample slot must tear down immediately when the last subscriber drops"
    );
}

#[test]
fn an_edit_is_relative_to_the_selected_fields_and_grant_even_after_a_refused_snapshot() {
    let eligible = Ticket::rule(|t| t.points >= 30);
    let permit = Permit::from(Ticket::rule(|t| t.tenant_id == 1));
    let questions = permit.answers(AllOrError { max_rows: 1 });
    let selection = Console::new("tickets", &questions)
        .unwrap()
        .parse("tickets where points >= 30 select id")
        .unwrap();
    let ticket = |id, tenant_id, points| Ticket {
        id,
        tenant_id,
        points,
        open: true,
        assignee: "Jo".into(),
        secret_note: "private".into(),
    };
    let rows = vec![ticket(7, 1, 30), ticket(3, 1, 30)];
    assert!(matches!(
        rows.ask(&selection),
        Err(WireExecError::Wire(WireError::SnapshotCapacityExceeded {
            max_rows: 1
        }))
    ));

    let before = &rows[0];
    let higher = ticket(7, 1, 31);
    assert!(matches!(
        Delta::matching(&eligible, Some(before), Some(&higher)).unwrap(),
        Some(Delta::Modified { .. })
    ));
    assert_eq!(selection.change(Some(before), Some(&higher)).unwrap(), None);
    let lower = ticket(7, 1, 29);
    let visible = rows[..1].ask(&selection).unwrap();
    assert_eq!(visible[0].1, json!({"id": 7}));
    assert_eq!(
        selection.change(Some(before), Some(&lower)).unwrap(),
        Some(Delta::Exited(visible[0].clone()))
    );
    assert_eq!(
        selection
            .change(Some(&ticket(7, 2, 30)), Some(&ticket(7, 2, 29)))
            .unwrap(),
        None
    );
}

#[test]
fn the_same_routed_edit_can_be_visible_to_only_one_listener() {
    let scope = Ticket::rule(|t| t.tenant_id == 1);
    let clear: Permit<Ticket> = scope.clone().into();
    let masked = Permit::new(
        scope,
        Guard::allow_unclassified().with(DenySecretVeilAssignee),
        (),
    );
    let query = WireQuery::try_from(json!({"select":["id", "assignee"]})).unwrap();
    let before = Ticket {
        id: 41,
        tenant_id: 1,
        open: true,
        points: 8,
        assignee: "Ada".into(),
        secret_note: "private".into(),
    };
    let after = Ticket {
        assignee: "Jo".into(),
        ..before.clone()
    };
    let mut router = Router::new();
    let mut listeners = BTreeMap::new();
    for (permit, sees_edit) in [(&clear, true), (&masked, false)] {
        let selection = permit
            .answers(AllOrError { max_rows: 1 })
            .compile(&query)
            .unwrap();
        let id = selection.subscribe(&mut router).unwrap();
        let mut view = KeyedView::new(1);
        let rows = std::slice::from_ref(&before).ask(&selection).unwrap();
        view.reset(rows.snapshot(1, 1, Some(1))).unwrap();
        listeners.insert(id, (selection, view, sees_edit));
    }
    let hits = router.route_pair(Some(&before), Some(&after)).unwrap();
    assert_eq!(hits.len(), 2);
    for (id, was, now) in hits {
        let (selection, mut view, sees_edit) = listeners.remove(&id).unwrap();
        let change = selection.change(was, now).unwrap();
        assert_eq!(change.is_some(), sees_edit);
        let mut fresh = view.clone();
        let batch = view.advance(&selection.identity(1, 1), 2, change).unwrap();
        let rows = std::slice::from_ref(&after).ask(&selection).unwrap();
        assert_eq!(batch, fresh.refresh(rows.snapshot(1, 1, Some(2))).unwrap());
        assert_eq!(batch.is_some(), sees_edit);
        assert_eq!(view.last_revision(), Some(2));
    }
}

#[test]
fn m4_wire_router_cdc_reconciles_identically_to_full_refresh_and_recovers_from_gaps() {
    let wq: WireQuery = serde_json::from_value(json!({
        "filter": {
            "and": [
                { "field": "open", "op": "eq", "value": true },
                { "field": "points", "op": "ge", "value": 8 }
            ]
        },
        "select": ["id", "points", "assignee"]
    }))
    .unwrap();
    let guard = Guard::allow_unclassified().with(DenySecretVeilAssignee);
    let permit = Permit::new(Ticket::rule(|t| t.tenant_id == 1), guard, ());
    let sel = permit
        .answers(AllOrError { max_rows: 64 })
        .compile(&wq)
        .unwrap();

    // Narrower extra permit denying `points` is refused before touching the router.
    let deny_points =
        Permit::from_guard(Guard::allow_unclassified().with(DenyColumn("points")), ());
    let mut router = Router::<Ticket>::new();
    assert!(matches!(
        permit
            .answers(AllOrError { max_rows: 64 })
            .compile(&wq)
            .unwrap()
            .under(&deny_points),
        Err(WireError::AccessDenied(_))
    ));
    assert!(router.is_empty());

    let sub_id = sel.subscribe(&mut router).unwrap();

    let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
        cases: 96,
        failure_persistence: None,
        ..Default::default()
    });
    let row_strat = (1u64..=10, 1u64..=2, any::<bool>(), 0i64..=16, 0u8..=3);
    let history_strat = prop::collection::vec(prop::collection::vec(row_strat, 0..=8), 6..=9);

    runner
        .run(&history_strat, |raw_snaps| {
            let mut snapshots: Vec<Vec<Ticket>> = Vec::with_capacity(raw_snaps.len());
            for rows in raw_snaps {
                let mut seen = BTreeMap::new();
                for (id, tenant_id, open, points, who) in rows {
                    seen.insert(
                        id,
                        Ticket {
                            id,
                            tenant_id,
                            open,
                            points,
                            assignee: format!("dev-{who}"),
                            secret_note: format!("sec-{id}-{points}"),
                        },
                    );
                }
                snapshots.push(seen.into_values().collect());
            }

            let mut cdc = KeyedView::<Vec<Scalar>, Value>::new(64);
            let mut cdc_map: BTreeMap<Vec<Scalar>, Value> = BTreeMap::new();

            // Baseline at rev 0.
            let initial_rows = (&snapshots[0]).ask(&sel).unwrap();
            let base = cdc.reset(initial_rows.snapshot(1, 1, Some(0))).unwrap();
            base.apply(&mut cdc_map);

            // A second consumer deliberately alternates inputs. One source revision
            // produces at most one visible batch, even when changing strategy.
            let mut refreshed = cdc.clone();
            let mut mixed = cdc.clone();
            let mut mixed_map = cdc_map.clone();

            fn by_id(rows: &[Ticket]) -> BTreeMap<u64, &Ticket> {
                rows.iter().map(|t| (t.id, t)).collect()
            }
            let mut prev_by_id = by_id(&snapshots[0]);
            let mut rev = 0u64;

            for (step, snap) in snapshots.iter().enumerate().skip(1) {
                let next_by_id = by_id(snap);

                // First cover CDC -> snapshot -> CDC. Then lose history and resume.
                if step == 4 {
                    let gap_rev = rev + 3;
                    let outcome = cdc.unchanged(&sel.identity(1, 1), gap_rev).unwrap_err();
                    prop_assert_eq!(
                        &outcome,
                        &KeyedError::HistoryLost {
                            expected: rev + 1,
                            observed: gap_rev,
                        }
                    );
                    prop_assert_eq!(
                        mixed.unchanged(&sel.identity(1, 1), gap_rev).unwrap_err(),
                        outcome
                    );
                    prop_assert!(!cdc.has_baseline() && !mixed.has_baseline());
                    let recovered_rows = snap.ask(&sel).unwrap();
                    let snapshot = recovered_rows.snapshot(1, 1, Some(gap_rev));
                    let replacement = mixed.refresh(snapshot.clone()).unwrap().unwrap();
                    prop_assert_eq!(
                        cdc.refresh(snapshot.clone()).unwrap(),
                        Some(replacement.clone())
                    );
                    prop_assert_eq!(refreshed.reset(snapshot).unwrap(), replacement.clone());
                    replacement.apply(&mut cdc_map);
                    prop_assert!(replacement.is_baseline());
                    replacement.apply(&mut mixed_map);
                    rev = gap_rev;
                } else {
                    rev += 1;
                    let mut ops = Vec::new();
                    let ids: std::collections::BTreeSet<_> =
                        prev_by_id.keys().chain(next_by_id.keys()).collect();
                    for id in ids {
                        let before = prev_by_id.get(id).copied();
                        let after = next_by_id.get(id).copied();
                        let hits = router.route_pair(before, after).unwrap();
                        let qualifies = |t: &Ticket| t.tenant_id == 1 && t.open && t.points >= 8;
                        let expected =
                            (before.is_some_and(qualifies), after.is_some_and(qualifies));
                        prop_assert_eq!(hits.len(), usize::from(expected.0 || expected.1));
                        let mut routed = None;
                        for (id, was, now) in hits {
                            prop_assert_eq!(id, sub_id);
                            prop_assert_eq!((was.is_some(), now.is_some()), expected);
                            routed = sel.change(was, now).unwrap();
                        }
                        prop_assert_eq!(&routed, &sel.change(before, after).unwrap());
                        ops.extend(routed);
                    }

                    let snapshot = snap.ask(&sel).unwrap().snapshot(1, 1, Some(rev));
                    let expected = refreshed.refresh(snapshot.clone()).unwrap();
                    let observed = if step % 2 == 0 {
                        mixed.refresh(snapshot).unwrap()
                    } else {
                        mixed
                            .advance(&sel.identity(1, 1), rev, ops.clone())
                            .unwrap()
                    };
                    let control = cdc.advance(&sel.identity(1, 1), rev, ops).unwrap();
                    prop_assert_eq!(&observed, &expected);
                    prop_assert_eq!(&control, &expected);
                    if let Some(change) = observed {
                        prop_assert!(!change.is_baseline());
                        change.apply(&mut mixed_map);
                    }
                    if let Some(change) = control {
                        change.apply(&mut cdc_map);
                    }
                }

                // Compare CDC-reconstructed state against fresh KeyedSelection query!
                let expected: BTreeMap<Vec<Scalar>, Value> =
                    snap.ask(&sel).unwrap().into_iter().collect();
                prop_assert_eq!(&cdc_map, &expected);
                prop_assert_eq!(&mixed_map, &expected);
                prop_assert_eq!(mixed.last_revision(), Some(rev));
                prev_by_id = next_by_id;
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn only_a_complete_read_of_the_same_subscription_can_report_exits() {
    let permit = Permit::from(Ticket::rule(|t| t.tenant_id == 1));
    let family = permit.answers(AllOrError { max_rows: 2 });
    let query = WireQuery::default();
    let selection = family.compile(&query).unwrap();
    let rows = [1, 2, 3].map(|id| Ticket {
        id,
        tenant_id: 1,
        open: true,
        points: 7,
        assignee: String::new(),
        secret_note: String::new(),
    });
    let answer = rows[..2].ask(&selection).unwrap();
    let mut view = KeyedView::new(2);
    view.reset(answer.clone().snapshot(42, 3, Some(7))).unwrap();
    // A capped prefix is never returned as an answer, even at the same revision.
    assert!(matches!(
        rows.as_slice().ask(&selection),
        Err(WireExecError::Wire(WireError::SnapshotCapacityExceeded {
            max_rows: 2
        }))
    ));
    assert!(
        family
            .compile(&WireQuery {
                take: Some(1),
                ..query.clone()
            })
            .is_err()
    );
    assert_eq!(view.len(), 2);
    let other = family.compile(&query).unwrap();
    let narrowed = family
        .compile(&query)
        .unwrap()
        .under(&Permit::from(Ticket::rule(|t| t.id == 1)))
        .unwrap();
    for foreign in [
        answer.clone().snapshot(43, 3, Some(7)),
        answer.clone().snapshot(42, 4, Some(7)),
        rows[..1].ask(&other).unwrap().snapshot(42, 3, Some(7)),
        rows[..2].ask(&narrowed).unwrap().snapshot(42, 3, Some(7)),
    ] {
        let mut old = view.clone();
        assert_eq!(
            old.refresh(foreign.clone()),
            Err(KeyedError::IdentityMismatch)
        );
        assert!(!old.has_baseline());
        assert_eq!(
            old.reset(foreign.clone()),
            Err(KeyedError::IdentityMismatch)
        );
        assert!(KeyedView::new(2).reset(foreign).unwrap().is_baseline());
    }
    let mut log = view.clone();
    assert_eq!(
        log.unchanged(&other.identity(42, 3), 8),
        Err(KeyedError::IdentityMismatch)
    );
    assert!(!log.has_baseline());
    // A real, exhaustive replacement at the same revision still proves absence.
    let replacement = rows[..1].ask(&selection).unwrap().snapshot(42, 3, Some(7));
    assert_eq!(
        view.refresh(replacement).unwrap(),
        Some(KeyedChange::Batch(vec![Delta::Exited(answer[1].clone())]))
    );
}
