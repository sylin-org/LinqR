// Each marker receives the exact Rust block with that name from the published guides.
mod readme {
    example!(ticket);

    /// The page the reader sees. Each figure it prints is checked against this run.
    const README: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../README.md"));

    pub(super) const STREAM: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../wiki/Follow-a-count.md"));
    const COMPARISON: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../LINQ-COMPARISON.md"
    ));

    fn backlog() -> Vec<Ticket> {
        [
            (41, true, None, 3),
            (42, true, Some("Jo"), 8),
            (43, true, None, 13),
            (44, false, None, 21),
        ]
        .map(|(id, open, assignee, points)| Ticket {
            id,
            open,
            assignee: assignee.map(String::from),
            points,
        })
        .into()
    }

    // Check each answer in its own example, independent of the surrounding prose.
    fn answers(name: &str, expected: &[&str]) {
        let marker = format!("<!-- example: {name} -->");
        let (_, block) = README.split_once(&marker).expect("README example");
        let comments: Vec<_> = block
            .lines()
            .take_while(|line| *line != "```")
            .filter_map(|line| line.strip_prefix("// "))
            .filter(|text| text.starts_with("result: ") || text.starts_with("emits: "))
            .collect();
        assert_eq!(comments, expected, "{name}");
    }

    #[tokio::test]
    async fn coming_from_dotnet() -> anyhow::Result<()> {
        use linqr_wire::WireResponse;

        let tickets = backlog();
        example!(net_count);
        assert_eq!(count, 2);
        example!(net_ids);
        assert_eq!(ids, [43, 42]);
        example!(net_totals);
        assert_eq!(totals.len(), 2);
        assert!(totals.contains(&(true, 24)) && totals.contains(&(false, 21)));

        #[derive(Queryable)]
        struct Reply {
            ticket_id: i64,
        }
        let replies = [41, 41, 44].map(|ticket_id| Reply { ticket_id });
        example!(net_replies);
        assert_eq!(replies_to_open, 2);

        example!(net_waiting);
        assert_eq!(badge, count);
        assert_eq!(queue.iter().map(|t| t.id).collect::<Vec<_>>(), [41, 43]);

        let db = linqr_sqlite::Sqlite::in_memory()?;
        let table = db.create_table_named::<Ticket>("tickets")?;
        db.insert_named("tickets", &tickets)?;
        example!(net_ask);
        assert_eq!((local, stored), (count, count));

        let mut badges = vec![];
        let mut show_badge = |n| badges.push(n);
        let edits = [
            "UPDATE tickets SET assignee = 'Jo' WHERE id = 41",
            "UPDATE tickets SET points = 5 WHERE id = 41",
        ];
        let signals = futures_util::stream::iter(edits.into_iter().map(|sql| {
            db.execute_batch(sql).unwrap();
        }));
        example!(net_watch);
        assert_eq!(badges, [2, 1]);

        let before = backlog().remove(0);
        let after = Ticket {
            assignee: Some("Jo".into()),
            ..before
        };
        example!(net_exit);
        assert!(matches!(change, Some(Delta::Exited(_))));
        assert!(matches!(
            Delta::matching(&waiting, Some(&after), Some(&before))?,
            Some(Delta::Entered(row)) if std::ptr::eq(row, &before)
        ));

        example!(net_diff);
        assert_eq!(tickets.query(proposed.test()).count()?, count);
        example!(net_moves);
        assert_eq!((added, removed), (vec![42], vec![41]));
        example!(net_witness);
        let witness = difference.is_satisfiable().materialize()?.expect("a seven-point ticket");
        assert!(!proposed.matches(&witness)? && broader.matches(&witness)?);
        for t in &tickets {
            assert_eq!(proposed.matches(t)?, broader.matches(t)?);
        }

        let input = COMPARISON
            .lines()
            .find(|line| line.starts_with("tickets where "))
            .expect("the support team's console query");
        let permit = Permit::from(Ticket::rule(|t| t.open));
        example!(readme_console);
        assert_eq!(tool["name"], "search_tickets");
        assert_eq!(answer, WireResponse::Count(2));
        Ok(())
    }

    #[test]
    fn quick_units() -> anyhow::Result<()> {
        example!(quick_units);
        assert!(String::from_utf8(bytes)?.contains("PT1.500000S"));
        Ok(())
    }

    #[test]
    fn quick_console() -> anyhow::Result<()> {
        let tickets = backlog();
        let permit = Permit::from(Ticket::rule(|t| t.points >= 10));
        let limits = linqr_wire::WireLimits::default();
        example!(quick_ask);
        assert_eq!(now, 2);
        assert!(waiting.on(&tickets).exists()?);
        assert!(!tickets.none(waiting.test())?);
        assert!(tickets.take(0).none(waiting.test())?);
        assert!(tickets.take(0).every(waiting.test())?);
        example!(quick_console);
        assert_eq!(tool["name"], "search");
        let linqr_wire::WireResponse::Rows(rows) = answer else { panic!("expected rows") };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], 43);
        assert!(console.parse("select id where open=true").is_err());
        Ok(())
    }

    #[test]
    fn alert_fires_while_the_feed_is_still_open() -> anyhow::Result<()> {
        use futures_util::{FutureExt, StreamExt, stream};
        use linqr_stream::Feed;

        let tickets = backlog();
        example!(readme_queue);
        assert_eq!(queue, [41, 43]);
        example!(alert_rule);

        // Only tickets 41 through 43 have arrived. The stream never yields 44 or EOF.
        let incoming = stream::iter(backlog().into_iter().take(3)).chain(stream::pending());
        let mut received = Vec::new();
        let send_alert = async |ticket| {
            received.push(ticket);
            Ok::<(), linqr_stream::FeedError>(())
        };
        example!(wiki_alert_query);
        let run = async {
            example!(wiki_alerts);
            Ok::<(), anyhow::Error>(())
        };
        assert!(run.now_or_never().is_none());
        assert_eq!(received, [(43, 13)]);
        Ok(())
    }

    #[tokio::test]
    async fn console_and_rust_select_the_same_five_arrivals() -> anyhow::Result<()> {
        use linqr_codec::Codec;
        use linqr_stream::Feed;
        use linqr_wire::WireLimits;

        // IDs arrive out of order. A sixth match tests the limit.
        let arrivals = || {
            let mut tickets = backlog();
            tickets.extend([(49, 8), (46, 21), (47, 7), (48, 9), (45, 13), (50, 8)].map(
                |(id, points)| Ticket { id, open: true, assignee: None, points },
            ));
            tickets
        };
        let tickets = backlog();
        example!(readme_queue);
        assert_eq!(queue, [41, 43]);
        example!(alert_rule);
        let incoming = futures_util::stream::iter(arrivals());
        let mut received = Vec::new();
        let send_alert = async |ticket| {
            received.push(ticket);
            Ok::<(), linqr_stream::FeedError>(())
        };
        example!(wiki_alert_query);
        example!(wiki_five_alerts);
        assert_eq!(received, [(43, 13), (49, 8), (46, 21), (48, 9), (45, 13)]);

        let input = STREAM
            .lines()
            .find(|line| line.ends_with(" take 5"))
            .expect("the closing console query");
        let codec = Codec::builder().schema("tickets", &[], Ticket::schema()).build()?;
        let command = codec.parse(input)?;
        assert_eq!(command.entity, "tickets");
        assert!(command.clauses.is_empty());
        let request = command.query;
        let permit = Permit::<Ticket>::unrestricted();
        let limits = WireLimits::default();
        let table = Feed::replay(arrivals());
        let format = linqr_codec::WireFormat::Json;
        let mut bytes = Vec::new();
        let sink = &mut bytes;
        example!(roadmap_requests);
        assert_eq!(tool["name"], "search");
        assert!(!bytes.is_empty());
        let linqr_wire::WireResponse::Rows(rows) = answer else { panic!("rows") };
        assert_eq!(rows.len(), received.len());
        for (row, (id, points)) in rows.iter().zip(received) {
            assert_eq!(row.as_object().unwrap().len(), 2);
            assert_eq!(row["id"], id);
            assert_eq!(row["points"], points);
        }
        Ok(())
    }

    #[tokio::test]
    async fn each_step_of_the_story_gives_the_answer_shown() -> anyhow::Result<()> {
        let tickets = backlog();
        for t in &tickets {
            let open = if t.open { "Yes" } else { "No" };
            let assignee = t.assignee.as_deref().unwrap_or("—");
            let row = format!("| {} | {open} | {assignee} | {} |", t.id, t.points);
            assert!(README.contains(&row.replace('—', "None")));
            assert!(COMPARISON.contains(&row));
        }
        example!(readme_now);
        answers("readme_now", &[&format!("result: {now}")]);
        example!(readme_queue);
        answers("readme_queue", &[&format!("result: {queue:?}")]);
        assert_eq!((now, queue), (2, vec![41, 43]));
        example!(readme_totals);
        assert_eq!((overall, visible), ((2, 16), (1, 13)));

        example!(readme_groups);
        assert_eq!(by_owner, [(None, 16), (Some("Jo".into()), 8)]);
        example!(readme_database);
        let signals = futures_util::stream::iter([(), ()]);
        example!(readme_follow);
        use futures_util::TryStreamExt;
        assert_eq!(stored, now);
        assert_eq!(updates.try_next().await?, Some(2));
        let mut edited = backlog();
        edited[0].assignee = Some("Jo".into());
        db.driver().replace_rows(&edited)?;
        assert_eq!(updates.try_next().await?, Some(1));
        edited[0].assignee = None;
        edited[2].assignee = Some("Jo".into());
        db.driver().replace_rows(&edited)?;
        assert_eq!(updates.try_next().await?, None);
        assert_eq!(edited.query(waiting.test()).select(|t| t.id).all()?, [41]);

        example!(readme_history);
        assert_eq!(waiting_samples, 2);
        example!(readme_proposed);
        assert_eq!(total, now);
        answers(
            "readme_proposed",
            &[&format!("result: {total}"), &format!("result: {joins:?}"), &format!("result: {leaves:?}")],
        );
        assert_eq!((joins, leaves), (vec![42], vec![41]));

        example!(readme_trust);
        assert!(matches!(submission, Ok(ticket) if std::ptr::eq(ticket, &tickets[2])));
        let findings: Vec<_> = findings.iter().map(|(t, v)| (t.id, v[0].code.as_str())).collect();
        assert_eq!(findings, [(42, "waiting"), (43, "large"), (44, "waiting")]);
        example!(readme_checked);
        answers("readme_checked", &[&format!("result: {eligible:?}")]);
        assert_eq!(eligible, [41, 43]);
        example!(readme_warning);
        answers("readme_warning", &[&format!("result: {flagged:?}")]);
        assert_eq!(flagged, [43]);

        let input = "tickets count";
        example!(readme_console);
        assert_eq!(tool["name"], "search_tickets");
        assert_eq!(answer, linqr_wire::WireResponse::Count(2));
        let json = answers.json(r#"{"terminal":"count"}"#)?;
        assert_eq!(tickets.ask(&json)?, answer);

        example!(provider_filter);
        assert_eq!(local, 2);
        example!(ticket_table);
        { example!(local_shortlist); }
        assert_eq!((stored, direct), (2, 2));
        example!(pg_waiting);
        let providers = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../PROVIDERS.md"));
        assert!(providers.contains(&format!("compiles to `{}`", predicate.sql().as_str())));

        {
            #[derive(Queryable)]
            struct TenantTicket {
                id: i64,
                tenant_id: u64,
                open: bool,
            }
            let current_tenant = 42u64;
            let table = db.create_table::<TenantTicket>()?;
            db.insert(&[
                TenantTicket { id: 1, tenant_id: 42, open: true },
                TenantTicket { id: 2, tenant_id: 99, open: true },
            ])?;
            example!(provider_scope);
            // Nothing written after the scope takes it off.
            let widened = (&tenant_table)
                .query(|_| true)
                .count()
                .await?;
            assert_eq!(widened, 1);
        }

        // Three tickets are worth eight points or more.
        assert_eq!(tickets.query(|t| t.points >= 8).count()?, 3);
        let widened = table
            .under(&waiting)
            .query(|_| true)
            .count()
            .await?;
        assert_eq!(widened, 2);

        example!(ticket_feed);
        example!(ticket_changes);
        example!(ticket_answers);

        // A sum that cannot fit in i64 is the same error on a vector and in a database.
        let workload = Ticket::plan().query(|t| t.open).sum(|t| t.points);
        let overflow = [(1, i64::MAX), (2, 1)].map(|(id, points)| Ticket {
            id,
            open: true,
            assignee: None,
            points,
        });
        let too_large = db.create_table_named::<Ticket>("oversized")?;
        db.insert_named("oversized", &overflow)?;
        assert_eq!(
            overflow.ask(&workload),
            Err(EvalError::ArithmeticOverflow)
        );
        assert!(matches!(
            too_large.ask(&workload).await,
            Err(linqr_store::StorageError::Eval(
                EvalError::ArithmeticOverflow
            ))
        ));
        Ok(())
    }
}

mod wiki {
    const CONSOLE: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../wiki/Build-a-query-language.md"));
    example!(wiki_program);

    #[test]
    fn review_queue() -> anyhow::Result<()> {
        main().unwrap();
        let tickets = backlog();
        example!(wiki_count);
        assert_eq!(queue, [41, 43]);
        assert!(waiting.matches(&tickets[0])?);
        assert!(!tickets.every(waiting.test())?);
        example!(wiki_reuse);
        example!(wiki_handoff);
        let flagged: Vec<_> = findings.iter().map(|(t, _)| t.id).collect();
        assert_eq!(flagged, [41, 43]);
        assert!(findings.iter().all(|(_, issues)| {
            issues.len() == 1 && issues[0].description == "Assign an owner"
        }));
        example!(wiki_rules);
        assert_eq!((today, tomorrow), (2, 2));
        assert_eq!(today, tickets.ask(&count)?);
        example!(wiki_difference);
        example!(wiki_ids);
        assert_eq!((added, removed), (vec![42], vec![41]));
        example!(wiki_proof);
        assert!(possible.witness().is_some());
        Ok(())
    }

    #[test]
    fn stage_order_and_errors() -> anyhow::Result<()> {
        let tickets = backlog();
        example!(wiki_first);
        assert_eq!(first.map(|t| t.id), Some(43));
        example!(wiki_rank);
        example!(wiki_windows);
        assert_eq!(open_in_top_two, [43]);
        assert_eq!(top_two_open, [43, 42]);
        example!(wiki_workload);
        assert_eq!((jobs, points), (2, 21));
        example!(wiki_failure);
        example!(wiki_guard);
        Ok(())
    }

    #[test]
    fn edits() -> anyhow::Result<()> {
        let tickets = backlog();
        example!(wiki_edit);
        example!(wiki_router);
        example!(wiki_visible_edit);
        example!(wiki_queue_cdc);
        assert_eq!(state.last_revision(), Some(11));
        assert!(matches!(changes.as_slice(), [
            (a, Delta::Exited(old)), (b, Delta::Entered(new))
        ] if *a == queue && *b == jo && old.id == 41 && new.id == 41));
        Ok(())
    }

    #[test]
    fn console() -> Result<(), Box<dyn std::error::Error>> {
        example!(wiki_codec);
        example!(wiki_answer);
        example!(wiki_discovery);
        let points = &schema["properties"]["points"];
        assert_eq!(points["type"], "integer");
        assert!(points["x-linqr-usages"].is_array());
        let all = console.parse("tickets count")?;
        assert_eq!(tickets.ask(&all)?, WireResponse::Count(3));
        assert!(CONSOLE.contains(&format!("{input} watch")));
        Ok(())
    }

    #[test]
    fn watched_command() -> Result<(), Box<dyn std::error::Error>> {
        example!(wiki_cli);
        // Replace the test harness arguments with the command a reader sees.
        drop(input);
        let input = CONSOLE.lines().find(|line| line.ends_with(" count watch")).unwrap().to_owned();
        example!(wiki_watch);
        assert!(command.clauses.has_flag("watch"));
        assert_eq!(
            edited.ask(&question)?,
            linqr_wire::WireResponse::Count(1)
        );
        Ok(())
    }

    #[tokio::test]
    async fn arrivals_and_refresh() -> anyhow::Result<()> {
        use linqr_sqlite::Sqlite;
        use linqr_stream::Feed;
        let tickets = backlog();
        example!(wiki_question);
        let db = Sqlite::in_memory()?;
        let table = db.create_table::<Ticket>()?;
        db.insert(&tickets)?;
        example!(wiki_ask);
        assert_eq!((local, stored), (2, 2));
        example!(wiki_cursor);
        assert_eq!(rows.position(), 2);
        example!(wiki_replay);
        assert_eq!(updates, [1, 2]);
        let tickets = backlog();
        let incoming = futures_util::stream::iter(tickets);
        example!(alert_rule);
        example!(wiki_alert_query);
        example!(wiki_send_alert);
        example!(wiki_alerts);
        example!(wiki_refresh);
        assert!(counts.try_next().await?.is_none());
        Ok(())
    }

    #[test]
    fn follow_each_arrival() {
        // The example defines its own current-thread main. Check the printed interleaving too.
        thread_local! {
            static TRACE: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        macro_rules! println {
            ($($arg:tt)*) => { TRACE.with_borrow_mut(|lines| lines.push(format!($($arg)*))) };
        }
        example!(wiki_live);
        main().unwrap();
        let lines = TRACE.take();
        assert_eq!(lines.len(), 6);
        let output = format!("```text\n{}\n```", lines.join("\n"));
        assert!(super::readme::STREAM.replace("\r\n", "\n").contains(&output), "{output}");
    }

    #[test]
    fn follow_sources() {
        example!(wiki_sources);
        main().unwrap();
    }

    #[tokio::test]
    async fn inspect_count() -> anyhow::Result<()> {
        use linqr_sqlite::Sqlite;
        let tickets = backlog();
        let reviews = Ticket::rule(|t| t.open && t.assignee.is_none()).count();
        let db = Sqlite::in_memory()?;
        let table = db.create_table::<Ticket>()?;
        db.insert(&tickets)?;
        example!(wiki_explain);
        Ok(())
    }
}

mod reference {
    use linqr_jsondoc::JsonDoc;
    use linqr_sqlite::Sqlite;
    use std::collections::{BTreeMap, HashMap, VecDeque};
    example!(entity);
    fn ticket(
        id: u64,
        tenant_id: u64,
        title: &str,
        open: bool,
        points: i64,
        priority: Priority,
    ) -> Ticket {
        let meta = Audit {
            updated_at: 100 * id as i64,
            priority,
            reviewer: None,
        };
        Ticket {
            id,
            tenant_id,
            title: title.into(),
            open,
            points,
            meta,
        }
    }

    fn seed() -> Vec<Ticket> {
        vec![
            ticket(1, 42, "rotate keys", true, 5, Priority::Medium),
            ticket(2, 42, "fix login", true, 8, Priority::Critical),
            ticket(3, 42, "update docs", false, 1, Priority::Low),
            ticket(4, 42, "patch cache", true, 3, Priority::High),
            ticket(5, 99, "other tenant", true, 13, Priority::Critical),
        ]
    }

    fn ids<'a>(rows: impl IntoIterator<Item = &'a Ticket>) -> Vec<u64> {
        rows.into_iter().map(|t| t.id).collect()
    }

    #[test]
    fn expressions() -> anyhow::Result<()> {
        let tickets = seed();
        assert_eq!(Ticket::schema().entity, "Ticket");
        assert_eq!(Ticket::schema().columns.len(), 8);
        example!(predicate);
        assert_eq!(ids(by_closure), [1, 2, 5]);
        assert_eq!(ids(by_macro), [1, 2, 5]);
        assert_eq!(ids(urgent_open), [2, 4, 5]);
        example!(named_condition);
        assert_eq!((count, everyone), (2, false));
        example!(summary);
        example!(verify);
        example!(sort);
        assert_eq!(ids(stacked), [2, 5, 4, 1, 3]);
        assert_eq!(ids(composite), [2, 5, 4, 1, 3]);
        assert_eq!(ids(cheap_then_open), [4]);
        example!(collect);
        assert_eq!(top.unwrap().id, 5);
        assert_eq!(ids(&owned), [3]);
        assert_eq!(titles[&3], "update docs");
        assert_eq!(points[&3], 1);
        example!(retain);
        assert_eq!(ids(&large), [2, 5]);
        example!(projection);
        assert_eq!(weights, [10, 16, 0, 6, 26]);
        assert_eq!(summaries.len(), 3);
        assert_eq!((summaries[1].id, summaries[1].weight), (2, 16));
        assert!(matches!(summaries[1].priority, Priority::Critical));
        example!(measure_inputs);
        example!(groups);
        example!(measures);
        example!(group_window);
        assert_eq!(ids(top_per_tenant), [1, 2, 5]);
        example!(analytic_window);
        assert_eq!(
            ranked,
            [
                (1, 3, Some(3), 9),
                (2, 4, Some(5), 17),
                (3, 1, None, 1),
                (4, 2, Some(1), 4),
                (5, 1, None, 13),
            ]
        );
        example!(watch);
        Ok(())
    }

    #[tokio::test]
    async fn reuse() -> anyhow::Result<()> {
        let tickets = seed();
        example!(map);
        assert_eq!(ids(critical), [2, 5]);
        assert_eq!(ids(from_vec), [2, 5, 4]);
        assert_eq!(ids(from_map), [2, 5, 4]);
        assert_eq!(queue, [2, 5, 4]);
        let sqlite_db = Sqlite::in_memory()?;
        let sqlite_owned = sqlite_db.create_table::<Ticket>()?;
        sqlite_db.insert(&tickets)?;
        let sqlite = &sqlite_owned;

        let json_db = JsonDoc::new();
        json_db.replace(&tickets)?;
        let docs_owned = json_db.collection::<Ticket>();
        let docs = &docs_owned;

        example!(sources);
        assert_eq!(ids(in_memory), [5, 4, 1]);
        assert_eq!(ids(&from_sqlite), [5, 4, 1]);
        assert_eq!(ids(&from_docs), [5, 4, 1]);
        assert_eq!(sqlite.query(|t| t.open).count().await?, 4);
        assert!(
            docs.query(q!(|t| t.meta.priority == Priority::Low)).exists()?
        );
        let backlog_in_sqlite: Vec<Ticket> = backlog.on(sqlite).all().await?;
        assert_eq!(ids(&backlog_in_sqlite), [2, 5, 4]);
        example!(scope);
        assert_eq!(ids(&widened), [1, 2, 3, 4]);
        assert_eq!(ids(&first_two), [2, 1]);
        let tenant99 = docs.scoped(|t| t.tenant_id == 99);
        assert_eq!((&tenant99).query(|_| true).count()?, 1);
        Ok(())
    }
}

#[test]
fn decimal_join() -> anyhow::Result<()> {
    use linqr::prelude::*;
    use linqr::Decimal;
    use std::str::FromStr;
    #[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
    enum Status {
        Paid,
        Pending,
    }
    #[derive(Queryable)]
    struct Order {
        id: i64,
        region: String,
        status: Status,
    }
    #[derive(Queryable)]
    struct OrderItem {
        order_id: i64,
        qty: Decimal,
        unit_price: Decimal,
    }
    let dec = |s: &str| Decimal::from_str(s).unwrap();
    let orders = vec![
        Order {
            id: 1,
            region: "NA".into(),
            status: Status::Paid,
        },
        Order {
            id: 2,
            region: "NA".into(),
            status: Status::Pending,
        },
        Order {
            id: 3,
            region: "EU".into(),
            status: Status::Paid,
        },
    ];
    let items = vec![
        OrderItem {
            order_id: 1,
            qty: dec("2"),
            unit_price: dec("10.50"),
        },
        OrderItem {
            order_id: 1,
            qty: dec("3"),
            unit_price: dec("5.00"),
        },
        OrderItem {
            order_id: 2,
            qty: dec("1"),
            unit_price: dec("100.00"),
        },
    ];
    example!(join);
    Ok(())
}

#[test]
fn relational_mapping() {
    example!(naming);
}

#[test]
fn unsupported_mean() {
    example!(refusal);
}

mod scenarios {
    use futures_util::stream;
    use linqr::prelude::*;
    use linqr_sqlite::Sqlite;
    use std::sync::Mutex;

    #[derive(Queryable)]
    struct Ticket {
        id: i64,
        owner: i64,
        open: bool,
        points: i64,
        title: String,
    }
    fn backlog_rows() -> Vec<Ticket> {
        [
            (1, 7, false, 13, "closed"),
            (2, 7, true, 5, "docs"),
            (3, 9, true, 8, "fix login"),
            (4, 7, true, 8, "fix bug"),
        ]
        .map(|(id, owner, open, points, title)| Ticket {
            id,
            owner,
            open,
            points,
            title: title.into(),
        })
        .into()
    }

    #[tokio::test]
    async fn backlog_queries() -> anyhow::Result<()> {
        let tickets = backlog_rows();
        let other_queue = vec![Ticket {
            id: 5,
            owner: 7,
            open: false,
            points: 8,
            title: "closed".into(),
        }];
        example!(exists);
        assert!(any_open);
        example!(sum);
        assert_eq!(points, 21);
        example!(materialized);
        assert_eq!((open.len(), points), (3, 21));
        example!(first_page);
        assert_eq!(first_page, [3, 4]);
        example!(queue);
        assert_eq!((here, elsewhere), (2, false));
        example!(next_id);
        assert_eq!(next_id, Some(3));
        example!(workload);
        assert_eq!(workload, [(7, 2, 13), (9, 1, 8)]);
        example!(pages);
        let store = Sqlite::in_memory()?;
        let db = store.create_table::<Ticket>()?;
        store.insert(&tickets)?;
        {
            let table = db.clone();
            let ticket = backlog_rows().remove(2);
            example!(named_rule_answers);
            assert!(qualifies);
            assert_eq!((here, there), (2, 2));
            assert_eq!(next.iter().map(|t| t.id).collect::<Vec<_>>(), [3, 4]);
        }
        example!(backlog);
        example!(totals);
        assert_eq!(totals, (3, 21));
        example!(ranked);
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), [3, 4]);
        let signals = stream::iter([(), ()]);
        example!(changes);
        assert!(answers.try_next().await?.is_none());
        let sqlite = db.clone();
        let incoming = stream::iter(backlog_rows());
        example!(watch_ids);
        assert_eq!(
            (
                local.progress.yielded,
                from_sqlite.progress.yielded,
                streamed.progress.yielded
            ),
            (3, 3, 3)
        );
        let ranked = (&db).order_by(|t| t.id).select(|t| t.id);
        let mut rendered = vec![];
        let mut render = |page: Vec<i64>| rendered.extend(page);
        example!(draw);
        assert_eq!(rendered, [1, 2, 3, 4]);

        {
            let table = db.clone();
            let signals = stream::iter([(), ()]);
            example!(rule_question_answers);
            assert_eq!((now, first), (2, Some(2)));

            example!(cutoff_impact);
            let witness = possible.materialize()?.expect("a lower cutoff admits a ticket");
            assert!(proposed.matches(&witness)? && !priority_backlog.matches(&witness)?);
            assert_eq!((here, visible), (1, 0));
            assert_eq!(tickets.query(added.test()).select(|t| t.id).all()?, [2]);

            let mut revised = backlog_rows();
            revised[1].points = 8;
            example!(cutoff_edit);
            assert!(matches!(queue_change, Some(Delta::Entered(t)) if t.id == 2));
            assert!(matches!(impact_change, Some(Delta::Exited(t)) if t.id == 2));
            assert_eq!(revised.ask(&count)?, 0);

            {
                let deliveries = [5, 5, 8].map(|points| Ticket {
                    points,
                    ..backlog_rows().remove(1)
                });
                let signals = stream::iter([()]);
                example!(cutoff_time);
                assert_eq!(arrivals, [1, 2]);
                assert_eq!(outstanding.try_next().await?, Some(1));
                store.replace_rows(&revised)?;
                assert_eq!(outstanding.try_next().await?, Some(0));
                assert_eq!(outstanding.try_next().await?, None);
            }
            assert_eq!(updates.try_next().await?, Some(3));

            revised[2].open = false;
            revised[0].open = true;
            store.replace_rows(&revised)?;
            assert_eq!(updates.try_next().await?, None);
        }
        Ok(())
    }

    #[derive(Queryable, Copy, Clone, PartialEq)]
    enum Status {
        Paid,
        Pending,
    }
    #[derive(Queryable)]
    struct Order {
        id: i64,
        status: Status,
    }
    #[derive(Queryable)]
    struct OrderItem {
        id: i64,
        order_id: i64,
        item_value: i64,
        item_count: i64,
        shipped: bool,
        ready: bool,
    }
    fn order_rows() -> (Vec<Order>, Vec<OrderItem>) {
        let orders = vec![
            Order {
                id: 1,
                status: Status::Paid,
            },
            Order {
                id: 2,
                status: Status::Pending,
            },
            Order {
                id: 3,
                status: Status::Paid,
            },
        ];
        let items = [
            (1, 1, 10, 2, true, true),
            (2, 1, 5, 3, true, true),
            (3, 2, 100, 1, false, false),
        ]
        .map(
            |(id, order_id, item_value, item_count, shipped, ready)| OrderItem {
                id,
                order_id,
                item_value,
                item_count,
                shipped,
                ready,
            },
        );
        (orders, items.into())
    }

    #[tokio::test]
    async fn relations() -> anyhow::Result<()> {
        let (orders, items) = order_rows();
        let db = Sqlite::in_memory()?;
        let db_orders = db.create_table::<Order>()?;
        db.insert(&orders)?;
        let db_items = db.create_table::<OrderItem>()?;
        db.insert(&items)?;
        example!(paid);
        assert_eq!(paid_total, 35);
        example!(waiting);
        assert_eq!(waiting, [3]);
        example!(bind);
        assert!(any);
        assert_eq!(local, [3]);
        assert_eq!(remote, local);
        example!(index);
        assert_eq!((supplied, waiting), (2, 1));
        example!(values);
        assert_eq!(values, [20, 15, 100]);
        assert_eq!(total, 135);
        example!(having);
        assert_eq!(large.select(|o| o.id).all()?, [1]);
        assert_eq!(ready.select(|o| o.id).all()?, [1, 3]);
        assert_eq!(packed.select(|o| o.id).all()?, [1]);
        Ok(())
    }

    #[tokio::test]
    async fn policies() -> anyhow::Result<()> {
        use linqr::guard::Guard;
        use linqr_cedar::cedar_policy::{Authorizer, Context, Entities, PolicySet, Request};
        use sqlx::Connection;
        let tickets = backlog_rows();
        let store = Sqlite::in_memory()?;
        let db = store.create_table::<Ticket>()?;
        store.insert(&tickets)?;
        example!(rules);
        assert_eq!(triage.accepted.len(), 3);
        assert!(audit.iter().any(|(t, _)| t.id == 1));
        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0].id, 1);

        let guard = Guard::allow_unclassified();
        let context = ();
        example!(guard);
        assert!(!summary.to_string().is_empty());
        assert_eq!(ids, [2, 3, 4]);
        let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:").await?;
        sqlx::query("CREATE TABLE tickets (id INTEGER, open INTEGER, points INTEGER)")
            .execute(&mut conn)
            .await?;
        let mut transaction = conn.begin().await?;
        for ticket in tickets {
            sqlx::query("INSERT INTO tickets VALUES (?,?,?)")
                .bind(ticket.id)
                .bind(ticket.open)
                .bind(ticket.points)
                .execute(&mut *transaction)
                .await?;
        }
        example!(transaction);
        assert_eq!(violations, [1]);
        transaction.rollback().await?;

        let policies: PolicySet =
            "permit(principal, action, resource) when { resource.open };".parse()?;
        let request = Request::builder()
            .principal(r#"User::"alice""#.parse()?)
            .action(r#"Action::"review""#.parse()?)
            .context(Context::empty())
            .build();
        let partial_response =
            Authorizer::new().is_authorized_partial(&request, &policies, &Entities::empty());
        example!(cedar);
        assert!(!condition.to_string().is_empty());
        assert_eq!(ids, [2, 3, 4]);
        #[derive(Queryable)]
        struct Invoice {
            id: i64,
            quantity: i64,
            total: i64,
        }
        let invoices = vec![
            Invoice {
                id: 1,
                quantity: 0,
                total: 9,
            },
            Invoice {
                id: 2,
                quantity: 3,
                total: 9,
            },
        ];
        let db = store.create_table::<Invoice>()?;
        store.insert(&invoices)?;
        example!(rate);
        assert_eq!(rejected_ids, [1]);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].0.id, 1);
        Ok(())
    }

    #[test]
    fn mongodb_guides() -> anyhow::Result<()> {
        use linqr_live::mongo as live;
use linqr_mongodb::{MongoSync};
        let Some(uri) = live::discover_uri() else {
            anyhow::ensure!(
                std::env::var_os("LINQR_REQUIRE_LIVE_DATABASES").is_none(),
                "MongoDB required"
            );
            eprintln!("SKIPPED MongoDB guide examples");
            return Ok(());
        };
        let uri = uri.as_str();
        let name = format!(
            "linqr_guides_{}",
            mongodb::bson::oid::ObjectId::new().to_hex()
        );
        let database_name = name.as_str();
        example!(mongo_orders);
        struct Cleanup(mongodb::sync::Database);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                self.0.drop().run().expect("drop disposable guide database");
            }
        }
        let raw_db = db.database().clone();
        let _cleanup = Cleanup(raw_db.clone());
        let (left, right) = order_rows();
        db.insert_ordered_named("orders", &left)?;
        db.insert_ordered_named("items", &right)?;
        example!(paid);
        assert_eq!(paid_total, 35);
        {
            #[derive(Queryable)]
            struct Ticket {
                id: u64,
                tenant_id: u64,
                title: String,
                open: bool,
                points: i64,
                assignee: Option<String>,
            }
            let data = [
                (1, 42, "fix", 8, None),
                (2, 42, "fix", 5, Some("bot")),
                (3, 99, "fix", 30, None),
            ]
            .map(|(id, tenant_id, title, points, assignee)| Ticket {
                id,
                tenant_id,
                title: title.into(),
                open: true,
                points,
                assignee: assignee.map(String::from),
            });
            db.insert_ordered_named("scoped", &data)?;
            example!(mongo_scope);
            assert_eq!((urgent.len(), urgent[0].id, points, open), (1, 1, 13, 2));
        }
        db.insert_ordered_named("tickets", &backlog_rows())?;
        tokio::runtime::Runtime::new()?.block_on(async {
            let client = mongodb::Client::with_uri_str(uri).await?;
            let raw_async_db = client.database(database_name);
            let open_ids = Ticket::plan().query(|t| t.open).select(|t| t.id);
            let ids = Mutex::new(vec![]);
            let percentages = Mutex::new(vec![]);
            let show_id = |id: &i64, _| ids.lock().unwrap().push(*id);
            let show_percent = |p| percentages.lock().unwrap().push(p);
            example!(mongo_watch);
            assert_eq!(remote.progress.yielded, 3);
            let mut ids = ids.into_inner().unwrap();
            ids.sort();
            assert_eq!(ids, [2, 3, 4]);
            assert_eq!(percentages.into_inner().unwrap().last(), Some(&100));
            Ok(())
        })
    }
}

#[tokio::test]
async fn compiler_and_scope() -> anyhow::Result<()> {
    use linqr::prelude::*;
    example!(compiler);
    #[derive(Queryable)]
    struct Row {
        id: i64,
        tenant_id: i64,
        open: bool,
    }
    let rows =
        [(0, 9, true), (1, 7, false), (2, 7, true), (3, 7, true)].map(|(id, tenant_id, open)| {
            Row {
                id,
                tenant_id,
                open,
            }
        });
    let plan = Row::plan().query(|r| r.tenant_id == 7);
    let (_, params) =
        prepare::<Row, linqr_sqlite::SqliteCompiler>(None, plan.count().plan(), Fetch::All)?;
    assert!(!params.is_empty());
    let sqlite = linqr_sqlite::Sqlite::in_memory()?;
    let db = sqlite.create_table::<Row>()?;
    sqlite.insert(&rows)?;
    example!(visible);
    assert_eq!(visible, 1);
    Ok(())
}

#[test]
fn nullable_equality() -> anyhow::Result<()> {
    use linqr::prelude::*;
    #[derive(Queryable)]
    struct Row {
        have: Option<i64>,
        want: Option<i64>,
    }
    let rows = vec![
        Row {
            have: None,
            want: None,
        },
        Row {
            have: None,
            want: Some(1),
        },
    ];
    example!(nullable);
    assert_eq!((plain.count()?, explicit.count()?), (1, 1));
    Ok(())
}

#[tokio::test]
async fn rust_files() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    for id in 0..10 {
        std::fs::write(root.join(format!("{id}.rs")), "x")?;
    }
    std::fs::write(root.join("notes.txt"), "y")?;
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        {
            example!(files);
            assert_eq!(bytes, 10);
        }
        example!(inventory);
        assert_eq!((bytes, count), (10, 10));
        assert_eq!(next.unwrap().len(), 1);
        Ok(())
    })
    .await?
}

#[test]
fn policy_and_index_advice() {
    example!(policy_and_indexes);
    assert!(Ticket { id: 1, points: 2 }.estimated());
    assert_eq!(policy.len(), 1);
    assert!(!advice.indexes.is_empty());
}

mod diagnostics {
    use linqr::prelude::*;
    use linqr_store::relational;
    use linqr_stream::Feed;

    /// The page the reader sees. Each compiler message it quotes is checked against a recorded case.
    const PAGE: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../DIAGNOSTICS.md"));
    const WORKSPACE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../");

    #[derive(Clone, Queryable)]
    struct Product {
        id: u64,
        available: bool,
        adult_only: bool,
        price: i64,
    }

    example!(diagnostic_nested);
    example!(diagnostic_table);

    #[test]
    fn each_quoted_error_is_a_recorded_diagnostic() {
        let page = PAGE.replace("\r\n", "\n");
        let mut lines = page.lines();
        let mut cases = 0;
        while let Some(line) = lines.next() {
            let Some(case) = line
                .strip_prefix("<!-- recorded: ")
                .and_then(|rest| rest.strip_suffix(" -->"))
            else {
                continue;
            };
            assert!(
                std::path::Path::new(&format!("{WORKSPACE}{case}.rs")).exists(),
                "{case}.rs is missing"
            );
            let recorded = std::fs::read_to_string(format!("{WORKSPACE}{case}.stderr"))
                .unwrap_or_else(|_| panic!("{case}.stderr is missing"));
            let recorded: Vec<&str> = recorded.lines().map(str::trim).collect();
            assert_eq!(lines.next(), Some("```text"), "{case} needs a text block");
            let mut quoted = 0;
            for line in lines.by_ref().take_while(|line| *line != "```") {
                assert!(
                    recorded.contains(&line.trim()),
                    "{case}.stderr does not record `{line}`"
                );
                quoted += 1;
            }
            assert!(quoted > 0, "{case} quotes nothing");
            cases += 1;
        }
        assert_eq!(cases, 15);
    }

    #[tokio::test]
    async fn each_fix_compiles_and_selects_the_expected_rows() -> anyhow::Result<()> {
        let products: Vec<Product> = [(1, true, false, 50), (2, true, false, 250), (3, false, true, 900)]
            .map(|(id, available, adult_only, price)| Product { id, available, adult_only, price })
            .into();
        let matching = |rule: &Rule<Product>| products.query(rule.test()).count();

        example!(diagnostic_terminal);
        assert_eq!(count, 3);
        example!(diagnostic_window);
        example!(diagnostic_bool);
        assert_eq!(matching(&priced)?, 3);
        example!(diagnostic_named);
        assert_eq!(count, 2);
        example!(diagnostic_value);
        assert_eq!(matching(&at_least)?, 2);
        #[derive(Clone, Copy, Debug, PartialEq)]
        struct OpaqueId(i64);
        impl linqr::entity::ColumnType for OpaqueId {
            const COL: linqr::entity::ColType = linqr::entity::ColType::I64;
            const DOMAIN: linqr::entity::ScalarDomain = linqr::entity::ScalarDomain::Signed {
                min: i64::MIN,
                max: i64::MAX,
            };
            fn to_scalar(&self) -> linqr::ir::Scalar { linqr::ir::Scalar::I64(self.0) }
            fn dup(&self) -> Self { *self }
            fn try_from_scalar(s: linqr::ir::Scalar) -> Result<Self, linqr::DecodeError> {
                i64::try_from_scalar(s).map(OpaqueId)
            }
        }
        #[derive(Projection)]
        struct Record { tag: OpaqueId }
        let records = vec![Record { tag: OpaqueId(1) }, Record { tag: OpaqueId(2) }];
        example!(diagnostic_flag);
        assert_eq!(records.query(exact.test()).count()?, 1);
        example!(diagnostic_inline);
        assert_eq!((matching(&half_price)?, matching(&above_five)?), (2, 3));
        example!(diagnostic_projection);
        assert_eq!((briefs.len(), briefs[0].id, briefs[0].price), (3, 1, 50));
        example!(diagnostic_saved);
        assert_eq!(rows[2], (3, 900));
        // The entity declarations on the page compile as written.
        assert_eq!((User::schema().entity, Person::schema().entity), ("User", "Person"));

        example!(diagnostic_await);
        assert_eq!(available.len(), 2);
        Ok(())
    }
}

#[test]
fn observatory() -> anyhow::Result<()> {
    use linqr::ir::Delta;
    use linqr_wire::{WireError, WireExecError, WireResponse};

    example!(observatory);
    example!(exposure_pick);
    assert_eq!(result, [3]);
    assert_eq!(frames.ask(&pick)?, [9]);
    example!(exposure_totals);
    assert_eq!((overall, western), ((3, 210), (2, 120)));
    let none = Frame::rule(|f| f.site == 3);
    assert!(frames.under(&none).ask(&pick)?.is_empty());
    assert_eq!(frames.under(&none).ask(&totals)?, (0, 0));
    example!(exposure_console);
    assert!(matches!(
        visible,
        Err(WireExecError::Wire(WireError::SnapshotCapacityExceeded { max_rows: 1 }))
    ));
    // Exactly one West match and one longer East exposure. The permit
    // travels with the question even when the source has no restrictions.
    let single = frames[..2].ask(&q)?;
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].1["id"], 7);
    assert!(frames[..1].ask(&q)?.is_empty());
    example!(exposure_edit);
    assert_eq!(longer, None);
    assert_eq!(shorter, Some(Delta::Exited(single[0].clone())));

    let limits = WireLimits { default_take: 1, max_take: 1 };
    let request = r#"{"filter":{"field":"seconds","op":"ge","value":60},"terminal":"count"}"#;
    example!(exposure_search);
    assert_eq!(tool["name"], "search");
    assert_eq!(answer, WireResponse::Count(2));
    assert!(matches!(
        answers.json(r#"{"take":2}"#),
        Err(WireError::TakeExceedsLimit { requested: 2, max: 1 })
    ));
    let first = answers.json(r#"{"order_by":[{"field":"id"}],"select":["id"]}"#)?;
    let WireResponse::Rows(rows) = frames.ask(&first)? else { panic!("expected rows") };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], 3);
    Ok(())
}
