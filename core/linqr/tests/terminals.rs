use linqr::prelude::*;
use std::collections::BTreeSet;
#[derive(Queryable, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Item {
    id: u64,
    name: String,
    score: i64,
    price: i64,
    qty: i64,
    active: bool,
}

#[cfg(feature = "policy")]
#[rules]
#[allow(dead_code)]
impl Item {
    #[must("PRICE_POS")]
    pub fn positive_price(&self) -> bool {
        self.price > 0
    }
}

fn sample_items() -> Vec<Item> {
    vec![
        Item {
            id: 10,
            name: "alpha".into(),
            score: 30,
            price: 25,
            qty: 2,
            active: true,
        },
        Item {
            id: 42,
            name: "beta".into(),
            score: 90,
            price: 15,
            qty: 4,
            active: true,
        },
        Item {
            id: 20,
            name: "gamma".into(),
            score: 10,
            price: -5,
            qty: 3,
            active: false,
        },
        Item {
            id: 30,
            name: "delta".into(),
            score: 30,
            price: 40,
            qty: 1,
            active: true,
        },
        Item {
            id: 50,
            name: "epsilon".into(),
            score: 70,
            price: 20,
            qty: 5,
            active: true,
        },
    ]
}

#[test]
fn direct_answers_on_collections_and_saved_questions() -> Result<(), EvalError> {
    let items = sample_items();
    let active = Item::rule(|i| i.active);
    let rows = items.query(active.test()).all()?;
    assert_eq!(rows.len(), 4);
    assert!(std::ptr::eq(rows[0], &items[0]));
    assert_eq!(
        items
            .query(active.test())
            .order_by(|i| i.id)
            .first()?
            .unwrap()
            .id,
        10
    );
    let set: BTreeSet<&Item> = items.query(|i| i.score >= 30).collect()?;
    assert_eq!(set.len(), 4);
    assert!(items.query(|i| !i.active).exists()?);
    assert_eq!(items.query(active.test()).sum(|i| i.price * i.qty)?, 250);
    let summary = active.aggregate(|g| (g.count(), g.score.sum(), g.price.max()));
    assert_eq!(items.as_slice().ask(&summary)?, (4, 220, Some(40)));
    let page = items
        .order_by(|i| (i.score.desc(), i.id))
        .page(2)
        .run()
        .unwrap();
    assert_eq!(
        page.items.iter().map(|i| i.id).collect::<Vec<_>>(),
        [42, 50]
    );
    #[cfg(feature = "policy")]
    {
        let audit = items.audit(&Item::declared_policy().unwrap())?;
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].0.id, 20);
        assert_eq!(audit[0].1[0].code, "PRICE_POS");
    }
    Ok(())
}

#[test]
fn first_exactly_and_distinct_answer_different_questions() -> Result<(), EvalError> {
    let rows = vec![7i64, 7];
    let exactly_two = i64::plan().exactly(2);
    for len in 0..=2 {
        let input = &rows[..len];
        assert_eq!(input.take(2).first()?, input.first());
        assert_eq!(input.ask(&exactly_two)?, len == 2);
        for n in [0, 1, 2, 3, usize::MAX] {
            assert_eq!(input.exactly(n)?, len == n);
        }
    }
    assert_eq!(rows.select(|n| *n).distinct().all()?, [7]);
    assert!(rows.take(1).exactly(1)?);
    let values = vec![2i64, 1, 0];
    let rates = || values.select(|n| 10 / *n);
    assert_eq!(rates().first()?, Some(5));
    assert!(!rates().exactly(1)?);
    assert_eq!(rates().exactly(2), Err(EvalError::DivisionByZero));
    Ok(())
}

#[test]
fn report_and_reusable_lifecycle_monitor_track_success_error_and_cancel() {
    let items = sample_items();

    let (rows, report_sync) = items.query(|i| i.active).measure().all().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(report_sync.progress.yielded, 4);
    assert_eq!(report_sync.progress.seen, Some(5));
    assert!(report_sync.progress.is_finished());

    // Monitor reused across heterogeneous query output types
    let mut starts = Vec::new();
    let mut finishes = Vec::new();
    let mut mon = Monitor::new()
        .on_start(|facts| starts.push(facts))
        .on_finish(|report| finishes.push(report.progress.yielded));
    assert_eq!(mon.last_report(), None);

    let vec_out: Vec<&Item> = items.query(|i| i.active).observe(&mut mon).all().unwrap().0;
    assert_eq!(vec_out.len(), 4);
    assert_eq!(mon.last_report().unwrap().progress.yielded, 4);

    let count_out: usize = items
        .query(|i| i.active)
        .observe(&mut mon)
        .count()
        .unwrap()
        .0;
    assert_eq!(count_out, 4);
    assert_eq!(mon.last_report().unwrap().progress.yielded, 1);

    let (sum_out, _) = items
        .as_slice()
        .query(|i| i.active)
        .observe(&mut mon)
        .sum(|i| i.score)
        .unwrap();
    assert_eq!(sum_out, 220);
    assert_eq!(mon.last_report().unwrap().progress.yielded, 1);
    drop(mon);

    assert_eq!(starts.len(), 3);
    assert_eq!(finishes, vec![4, 1, 1]);

    // on_error fires on DivisionByZero without on_finish or on_cancel
    let mut error_seen = None;
    let mut finished = false;
    let mut canceled = false;
    let err = vec![2i64, 0]
        .select(q!(|n| 10 / *n))
        .observe(
            Monitor::new()
                .on_error(|e, p| error_seen = Some((e.to_string(), p.yielded)))
                .on_finish(|_| finished = true)
                .on_cancel(|_| canceled = true),
        )
        .all()
        .unwrap_err();
    assert_eq!(err, EvalError::DivisionByZero);
    assert!(error_seen.is_some());
    assert_eq!(error_seen.unwrap().1, 1);
    assert!(!finished);
    assert!(!canceled);

    // Mid-stream drop of Rows fires on_cancel with exact partial yielded count
    let mut canceled_at = None;
    let mut finish_called = false;
    let mut error_called = false;
    {
        let mut cursor = items
            .order_by(|i| i.id)
            .observe(
                Monitor::new()
                    .on_cancel(|p| canceled_at = Some(p.yielded))
                    .on_finish(|_| finish_called = true)
                    .on_error(|_, _| error_called = true),
            )
            .stream();
        assert_eq!(cursor.next().unwrap().unwrap().id, 10);
        assert_eq!(cursor.next().unwrap().unwrap().id, 20);
        assert_eq!(cursor.position(), 2);
    }
    assert_eq!(canceled_at, Some(2));
    assert!(!finish_called);
    assert!(!error_called);
}

#[test]
fn rows_pages_and_callbacks_share_delivery() -> Result<(), Box<dyn std::error::Error>> {
    let items = sample_items();
    let mut rows = items.order_by(|i| i.id).stream();
    let mut ids = Vec::new();
    while let Some(item) = rows.next()? {
        ids.push(item.id);
    }
    assert!(rows.report().is_some());
    assert_eq!(ids, [10, 20, 30, 42, 50]);

    let mut pages = items.order_by(|i| i.id).chunks(3)?;
    for expected in ids.chunks(3) {
        let page = pages.next()?.unwrap();
        assert_eq!(page.iter().map(|i| i.id).collect::<Vec<_>>(), expected);
    }
    assert!(pages.next()?.is_none());
    assert_eq!(pages.position(), 5);
    assert_eq!(pages.percent(), Some(100));

    let mut visited = Vec::new();
    let report = items
        .query(|i| i.active)
        .order_by(|i| i.id)
        .for_each(|item| visited.push(item.id))?;
    assert_eq!(visited, [10, 30, 42, 50]);
    assert_eq!(report.progress.yielded, 4);

    // Mid-loop user error cancels cleanly and fires on_cancel with exact yielded count
    let mut canceled_at = None;
    let mut finished = false;
    let mut errored = false;
    let mut partial = Vec::new();
    let loop_err = items
        .as_slice()
        .order_by(|i| i.id)
        .observe(
            Monitor::new()
                .on_cancel(|p| canceled_at = Some(p.yielded))
                .on_finish(|_| finished = true)
                .on_error(|_, _| errored = true),
        )
        .try_for_each(|item| {
            partial.push(item.id);
            if partial.len() == 2 {
                return Err(EvalError::DivisionByZero);
            }
            Ok::<(), EvalError>(())
        })
        .unwrap_err();
    assert_eq!(loop_err, EvalError::DivisionByZero);
    assert_eq!(partial, vec![10, 20]);
    assert_eq!(canceled_at, Some(2));
    assert!(!finished);
    assert!(!errored);
    Ok(())
}

#[test]
fn find_supports_u64_refs_string_keys_and_custom_key_attributes() {
    #[derive(Queryable, Debug, PartialEq)]
    struct User {
        #[linqr(key)]
        username: String,
        role: String,
    }

    #[derive(Queryable, Debug, PartialEq)]
    struct Account {
        #[linqr(key)]
        code: u64,
        tier: i64,
    }

    let items = sample_items();
    let key_ref = 42u64;
    assert_eq!(items.find(42).unwrap().unwrap().name, "beta");
    assert_eq!(items.find(&key_ref).unwrap().unwrap().name, "beta");
    assert!(items.query(|i| !i.active).find(42).unwrap().is_none());

    let find_q = Item::plan().find(42);
    assert_eq!(
        items.ask(&find_q).unwrap(),
        items.as_slice().ask(&find_q).unwrap()
    );

    let users = vec![
        User {
            username: "alice".into(),
            role: "admin".into(),
        },
        User {
            username: "bob".into(),
            role: "viewer".into(),
        },
    ];
    assert_eq!(users.find("alice").unwrap().unwrap().role, "admin");
    assert!(users.find("charlie").unwrap().is_none());

    let user_q = User::plan().find("bob");
    assert_eq!(users.ask(&user_q).unwrap().unwrap().role, "viewer");

    let accounts = vec![
        Account { code: 100, tier: 1 },
        Account { code: 200, tier: 3 },
    ];
    assert_eq!(accounts.find(200).unwrap().unwrap().tier, 3);
    assert_eq!(accounts.find(&100).unwrap().unwrap().tier, 1);
}

#[test]
fn every_and_none_match_frontends_vacuous_truth_short_circuit_and_null_semantics() {
    #[derive(Queryable, Debug)]
    struct ScoreRow {
        id: u64,
        score: Option<i64>,
        divisor: i64,
    }

    // Vacuous truth on empty slice (both frontends + detached Plan Questions)
    let empty: &[ScoreRow] = &[];
    let every_plain_q = ScoreRow::plan().every(|r| r.score > Some(0));
    let every_macro_q = ScoreRow::plan().every(q!(|r| r.score > Some(0)));
    assert_eq!(every_plain_q.describe(), every_macro_q.describe());
    let none_plain_q = ScoreRow::plan().none(|r| r.score > Some(0));
    let none_macro_q = ScoreRow::plan().none(q!(|r| r.score > Some(0)));
    assert_eq!(none_plain_q.describe(), none_macro_q.describe());

    assert!(empty.every(|r| r.score > Some(0)).unwrap());
    assert!(empty.every(q!(|r| r.score > Some(0))).unwrap());
    assert!(empty.ask(&every_plain_q).unwrap());
    assert!(empty.none(|r| r.score > Some(0)).unwrap());
    assert!(empty.none(q!(|r| r.score > Some(0))).unwrap());
    assert!(empty.ask(&none_plain_q).unwrap());

    // Strict two-valued Option<i64> None handling: None > Some(0) is false
    let only_none = [ScoreRow {
        id: 1,
        score: None,
        divisor: 1,
    }];
    assert!(!only_none.every(|r| r.score > Some(0)).unwrap());
    assert!(!only_none.every(q!(|r| r.score > Some(0))).unwrap());
    assert!(!only_none.ask(&every_macro_q).unwrap());

    assert!(only_none.none(|r| r.score > Some(0)).unwrap());
    assert!(only_none.none(q!(|r| r.score > Some(0))).unwrap());
    assert!(only_none.ask(&none_macro_q).unwrap());

    // Early counterexample / witness rejection before hitting a later division by zero
    let short_circuit = [
        ScoreRow {
            id: 1,
            score: Some(5),
            divisor: 2,
        },
        ScoreRow {
            id: 2,
            score: Some(10),
            divisor: 0,
        },
    ];
    assert_eq!(short_circuit.every(q!(|r| 10 / r.divisor > 10)), Ok(false));
    assert_eq!(short_circuit.none(q!(|r| 10 / r.divisor > 1)), Ok(false));
    assert_eq!(
        short_circuit
            .query(|r| r.id >= 1)
            .every(|r| r.score > Some(0)),
        Ok(true)
    );
    assert_eq!(
        short_circuit
            .query(|r| r.id >= 1)
            .none(|r| r.score < Some(0)),
        Ok(true)
    );
}

#[test]
fn top_and_bottom_agree_across_frontends_and_detached_plans() {
    let items = sample_items();

    // .top(3, |x| x.score) & .top(3, q!(|x| x.price * x.qty))
    let top_plain = items.top(3, |x| x.score).unwrap();
    let top_q = items.top(3, q!(|x| x.score)).unwrap();
    let top_plan = Item::plan().top(3, q!(|x| x.score));
    assert_eq!(top_plain, top_q);
    assert_eq!(top_plain, items.ask(&top_plan).unwrap());
    assert_eq!(
        top_plain.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![42, 50, 10]
    );

    let top_expr_plain = items.top(3, |x| x.price * x.qty).unwrap();
    let top_expr_q = items.top(3, q!(|x| x.price * x.qty)).unwrap();
    assert_eq!(top_expr_plain, top_expr_q);
    assert_eq!(
        top_expr_plain.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![50, 42, 10]
    );

    // .bottom(2, |x| (x.score, x.id))
    let bottom_plain = items.bottom(2, |x| (x.score, x.id)).unwrap();
    let bottom_q = items.bottom(2, q!(|x| (x.score, x.id))).unwrap();
    let bottom_plan = Item::plan().bottom(2, |x| (x.score, x.id));
    assert_eq!(bottom_plain, bottom_q);
    assert_eq!(bottom_plain, items.ask(&bottom_plan).unwrap());
    assert_eq!(
        bottom_plain.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![20, 10]
    );
}

#[test]
fn all_materializes_the_final_selection() {
    let items = sample_items();

    // Whole rows, after a filter and a sort.
    let direct = items
        .query(|x| x.score >= 70)
        .order_by(|x| x.id)
        .all()
        .unwrap();
    assert_eq!(
        direct.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![42, 50]
    );

    // A projection, from either frontend.
    let pairs = items
        .query(|x| x.score >= 70)
        .order_by(|x| x.id)
        .select(|x| (x.id, x.name))
        .all()
        .unwrap();
    let pairs_q = items
        .query(q!(|x| x.score >= 70))
        .order_by(q!(|x| x.id))
        .select(q!(|x| (x.id, x.name)))
        .all()
        .unwrap();
    assert_eq!(pairs, pairs_q);
    assert_eq!(
        pairs,
        vec![(42, "beta".to_string()), (50, "epsilon".to_string())]
    );

    // A computed value, and the same question saved from a detached plan.
    let prices = items.select(|x| x.price + 10).all().unwrap();
    let prices_q = items.select(q!(|x| x.price + 10)).all().unwrap();
    let saved = Item::plan().select(q!(|x| x.price + 10)).all();
    assert_eq!(prices, prices_q);
    assert_eq!(prices, items.ask(&saved).unwrap());
    assert_eq!(prices, vec![35, 25, 5, 50, 30]);

    // A window is part of the query, so the direct form returns the window.
    let first_two = items.order_by(|x| x.id).take(2).all().unwrap();
    assert_eq!(first_two.len(), 2);

    // A failing row is reported the same way.
    let failing = items.select(|x| x.price / (x.qty - x.qty)).all();
    assert!(failing.is_err());

    // A monitor or a report attaches to the same fetch.
    let mut seen = Vec::new();
    let (ids, report) = items
        .query(|x| x.score >= 70)
        .order_by(|x| x.id)
        .select(|x| x.id)
        .observe(Monitor::new().on_item(|id: &u64, _| seen.push(*id)))
        .all()
        .unwrap();
    assert_eq!(
        (ids.as_slice(), seen.as_slice()),
        (&[42, 50][..], &[42, 50][..])
    );
    let (named_ids, named_report) = items
        .query(|x| x.score >= 70)
        .order_by(|x| x.id)
        .select(|x| x.id)
        .measure()
        .all()
        .unwrap();
    assert_eq!(ids, named_ids);
    assert_eq!(report.progress, named_report.progress);
    let groups = items.group_by(|x| x.active).all().unwrap();
    let counts = items
        .group_by(|x| x.active)
        .select(|g| (g.key(), g.count()))
        .all()
        .unwrap();
    assert_eq!(
        counts,
        groups
            .iter()
            .map(|(k, v)| (*k, v.len() as u64))
            .collect::<Vec<_>>()
    );
}

#[test]
fn questions_and_groupings_can_share_a_plan() {
    let plan = Item::plan().query(|i| i.active);
    let _ = plan.every(|i| i.price > 0);
    let _ = plan.none(|i| i.price < 0);
    let _ = plan.top(2, |i| i.score);
    let _ = plan.bottom(2, |i| i.score);
    let _ = plan.group_by(|i| i.name);
    #[cfg(feature = "policy")]
    let _ = plan.audit(&Item::declared_policy().unwrap());
    let items = sample_items();
    assert_eq!(
        items.ask(&plan.count()).unwrap(),
        items.iter().filter(|i| i.active).count()
    );
}

#[test]
fn prelude_preserves_standard_collection_first() {
    let bytes = Vec::from([1_u8, 2]);
    let numbers = Vec::from([10_i64, 20]);
    let names = Vec::from([String::from("one")]);
    let rows = sample_items();
    assert_eq!(bytes.first(), Some(&1));
    assert_eq!(numbers.first(), Some(&10));
    assert_eq!([1_i64, 2].first(), Some(&1));
    assert_eq!(names.first().map(String::as_str), Some("one"));
    assert_eq!(rows.first().map(|row| row.id), Some(10));
    assert_eq!(rows.as_slice().first(), rows.first());
    assert_eq!(BTreeSet::from([2_i64, 1]).first(), Some(&1));
}

#[test]
fn first_respects_the_source_and_its_rules() -> Result<(), EvalError> {
    let rows = sample_items();
    let inactive = Item::rule(|i| !i.active);
    assert_eq!(rows.ask(&Item::plan().first())?, rows.first());
    assert_eq!(rows.query(|i| !i.active).first()?, Some(&rows[2]));
    assert_eq!(rows.query(inactive.test()).first()?, Some(&rows[2]));
    assert_eq!(rows.scoped(|i| !i.active).first()?, Some(&rows[2]));
    #[cfg(feature = "guard")]
    {
        let permit = Permit::from(inactive);
        assert_eq!(rows.under(&permit).first().unwrap(), Some(&rows[2]));
    }
    assert_eq!(rows.into_source().first()?.map(|i| i.id), Some(10));
    Ok(())
}

#[test]
fn requested_memory_totals_count_the_selection_and_groups_know_their_size() {
    let items = sample_items();
    let active = items.iter().filter(|i| i.active).count() as u64;
    let mut plain = items.query(|i| i.active).stream();
    assert!(plain.next().unwrap().is_some());
    assert_eq!(plain.total(), None);
    let mut rows = items.query(|i| i.active).with_total().stream();
    assert!(rows.next().unwrap().is_some());
    assert_eq!(rows.total(), Some(active));
    let mut owned = items
        .clone()
        .into_source()
        .query(|i| i.active)
        .skip(1)
        .select(|i| i.id)
        .with_total()
        .stream();
    assert_eq!(owned.pull(100).unwrap().unwrap().len() as u64, active - 1);
    assert_eq!(owned.total(), Some(active - 1));
    let mut grouped = items
        .group_by(|i| i.active)
        .select(|g| (g.key(), g.count()))
        .stream();
    assert!(grouped.next().unwrap().is_some());
    assert_eq!(grouped.total(), Some(2));
    let mut empty = items.query(|i| i.id == 999).with_total().stream();
    assert_eq!(empty.next().unwrap(), None);
    assert_eq!(empty.total(), Some(0));
}
