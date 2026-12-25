//! A field or a measure has meaning only in the capture that created it.
use linqr::prelude::*;

#[derive(Queryable, Clone, Debug)]
struct Ticket {
    id: i64,
    title: String,
    points: i64,
}

fn tickets() -> Vec<Ticket> {
    vec![
        Ticket {
            id: 1,
            title: "left 1".into(),
            points: 10,
        },
        Ticket {
            id: 2,
            title: "left 2".into(),
            points: 20,
        },
    ]
}

#[test]
fn flat_right_columns_follow_the_left_schema() {
    let tickets = tickets();
    let labels = vec![(2i64, "right 2".to_string())];
    let ids = vec![2i64];
    let expected = vec![(2, "right 2".to_string())];
    let plain = tickets
        .join(labels.on(|t, p| t.id == p.0))
        .select(|t, p| (t.id, p.1))
        .all();
    let explicit = tickets
        .join(labels.on(q!(|t, p| t.id == p.0)))
        .select(q!(|t, p| (t.id, p.1)))
        .all();
    assert_eq!(plain, Ok(expected));
    assert_eq!(explicit, plain);
    assert_eq!(
        tickets.with(labels.on(q!(|t, p| t.id == p.0))).count(),
        Ok(1)
    );
    assert_eq!(tickets.with(ids.on(q!(|t, id| t.id == *id))).count(), Ok(1));
    let unmatched = tickets
        .without(ids.on(q!(|t, id| t.id == *id)))
        .select(|t| t.id)
        .all();
    assert_eq!(unmatched, Ok(vec![1]));
}

#[test]
fn flat_left_and_right_share_the_join_capture() {
    let tickets = tickets();
    let labels = vec![(2i64, "right 2".to_string())];
    let ids = vec![2i64];
    let left = labels.as_slice().query(|p| p.0 > 0);
    let result = left
        .join(tickets.on(q!(|p, t| p.0 == t.id)))
        .select(q!(|p, t| (p.1, t.title)))
        .all();
    assert_eq!(
        result,
        Ok(vec![("right 2".to_string(), "left 2".to_string())])
    );
    let both = labels
        .as_slice()
        .query(|p| p.0 > 0)
        .join(ids.on(q!(|p, id| p.0 == *id)))
        .select(q!(|p, id| (p.1, *id)))
        .all();
    assert_eq!(both, Ok(vec![("right 2".to_string(), 2)]));
}

#[test]
fn every_explicit_input_belongs_to_the_same_capture() {
    let valid = Ticket::rule(|outer| {
        let inner = Ticket::rule(|local| {
            (q!(|a: &TicketProxy, b: &TicketProxy| a.id < b.points))(local, outer)
        });
        assert_eq!(inner.capture_error(), Some(CaptureError::ForeignCapture));
        (q!(|a: &TicketProxy| a.points > 0))(outer)
    });
    assert_eq!(valid.capture_error(), None);
}

fn foreign<T: std::fmt::Debug>(result: Result<T, EvalError>) {
    assert_eq!(
        result.unwrap_err(),
        EvalError::Capture(CaptureError::ForeignCapture)
    );
}

#[test]
fn a_measure_cannot_alias_a_local_expression_or_a_missing_slot() {
    let data = tickets();
    let valid = Ticket::plan().aggregate(|outer| {
        let sum = (outer.id + 1).sum();
        let other = Ticket::plan()
            .query(|t| t.points + 500 > 0)
            .aggregate(|_| sum);
        foreign(data.ask(&other));
        let sum = (outer.id + 1).sum();
        let missing = Ticket::plan().aggregate(|_| sum);
        foreign(data.ask(&missing));
        foreign(Vec::<Ticket>::new().ask(&missing));
        let nested = Ticket::plan().aggregate(|s| (s.count(), (outer.id + 1).avg()));
        foreign(data.ask(&nested));
        (outer.id + 1).sum()
    });
    assert_eq!(data.ask(&valid), Ok(5));
}

#[test]
fn a_direct_measure_cannot_alias_the_same_field_number_on_another_type() {
    #[derive(Queryable, Clone, Debug)]
    struct Swapped {
        points: i64,
        id: i64,
    }
    let other = vec![Swapped {
        points: 900,
        id: 10,
    }];
    let _ = Ticket::plan().aggregate(|outer| {
        let sum = outer.id.sum();
        let inner = Swapped::plan().aggregate(|_| sum);
        foreign(other.ask(&inner));
        (outer.id + 1).sum()
    });
}

#[test]
fn group_keys_cannot_change_identity_or_width() {
    let data = tickets();
    let _ = Ticket::plan()
        .group_by(|t| (t.id, t.points))
        .select(|outer| {
            foreign(data.group_by(|t| t.id).select(|_| outer.key()).all());
            outer.key()
        });
    let _ = Ticket::plan().group_by(|t| t.points).select(|outer| {
        let inner = Ticket::plan().group_by(|t| t.id).select(|_| outer.key());
        foreign(inner.on(&data).all());
        outer.key()
    });
}

#[test]
fn portable_and_member_retaining_groups_reject_foreign_measures() {
    let data = tickets();
    let _ = Ticket::plan().group_by(|t| t.id).select(|outer| {
        let max = (outer.id + 1).max();
        let groups = || data.query(|t| t.points + 500 > 0).group_by(|t| t.id);
        foreign(groups().select(|g| (g.key(), max)).all());
        let max = (outer.id + 1).max();
        foreign(groups().select(|g| (g.key(), max, g.rows())).all());
        outer.count()
    });
}

#[test]
fn valid_summary_and_group_measures_agree_with_rust_arithmetic() {
    let data = tickets();
    let sum: i64 = data.iter().map(|t| t.points + 1).sum();
    let mean = sum as f64 / data.len() as f64;
    let totals = data.aggregate(|s| ((s.points + 1).sum(), s.value(q!(|t| t.points + 1)).avg()));
    assert_eq!(totals, Ok((sum, Some(mean))));
    let groups = data
        .group_by(|t| t.id > 0)
        .select(|g| {
            (
                g.key(),
                g.value(q!(|t| t.points + 1)).sum(),
                (g.points + 1).avg(),
            )
        })
        .all();
    assert_eq!(groups, Ok(vec![(true, sum, Some(mean))]));
}

#[test]
fn a_nested_flat_input_keeps_its_offset_before_an_optional_join() {
    let data = tickets();
    let tags = vec![(1i64, (11i64, 101i64)), (2, (22, 202))];
    let other = vec![Ticket {
        id: 11,
        title: "match".into(),
        points: 901,
    }];
    let joined = data
        .join(tags.on(q!(|t, p| t.id == p.0)))
        .left_join(other.on(q!(|_, p, u| p.1.0 == u.id)))
        .select(q!(|t, p, u| (t.id, p.1.1, u.points)))
        .all();
    assert_eq!(joined, Ok(vec![(1, 101, Some(901)), (2, 202, None)]));
}

#[test]
fn a_foreign_input_is_refused_even_if_its_field_number_is_out_of_range() {
    #[derive(Queryable)]
    struct Small {
        id: i64,
    }
    let _ = Ticket::rule(|outer| {
        let bad = Small::rule(|local| {
            (q!(|a: &SmallProxy, b: &TicketProxy| a.id < b.points))(local, outer)
        });
        assert_eq!(bad.capture_error(), Some(CaptureError::ForeignCapture));
        (q!(|t: &TicketProxy| t.id == 1))(outer)
    });
}

#[test]
fn reassembled_flat_inputs_must_represent_one_contiguous_row() {
    type Pair = <(i64, i64) as Queryable>::Proxy;
    let invalid = <(i64, i64)>::rule(|pair| (q!(|p: &Pair| p.0 < p.1))(&(pair.1, pair.0)));
    assert_eq!(
        invalid.capture_error(),
        Some(CaptureError::InvalidReference)
    );
}

#[derive(Projection, Debug, PartialEq)]
struct Totals {
    count: u64,
    sum: i64,
}

#[test]
fn derived_shapes_validate_every_leaf_before_projection_mapping() {
    let data = tickets();
    let valid = Ticket::plan().aggregate(|s| {
        let invalid = Ticket::plan()
            .select(|t| t.points)
            .aggregate(|local| Totals(local.count(), s.id.sum()));
        foreign(data.ask(&invalid));
        let by_points = Ticket::plan()
            .select(|t| t.points)
            .group_by(|p| *p)
            .select(|g| Totals(g.count(), s.id.sum()));
        foreign(by_points.on(&data).all());
        foreign(
            data.select(|t| t.points)
                .group_by(|p| *p)
                .select(|g| (g.key(), (s.count(), g.rows())))
                .all(),
        );
        Totals(s.count(), s.points.sum())
    });
    assert_eq!(data.ask(&valid), Ok(Totals { count: 2, sum: 30 }));
}

#[test]
fn slots_remain_distinct_across_builders_and_threads() {
    fn send_sync<T: Send + Sync>(_: &T) {}
    let data = tickets();
    let grouped = data
        .group_by(|t| t.id)
        .select(|g| (g.key(), g.points.sum(), g.rows()));
    send_sync(&grouped);
    let slot = std::thread::spawn(|| {
        let slot = std::cell::Cell::new(None);
        let _ = Ticket::plan().aggregate(|s| {
            slot.set(Some(s.id.sum()));
            s.count()
        });
        slot.take().unwrap()
    })
    .join()
    .unwrap();
    let invalid = Ticket::plan().aggregate(|_| slot);
    send_sync(&invalid);
    foreign(data.ask(&invalid));
}

#[test]
fn optional_presence_uses_the_owner_of_its_row() {
    #[derive(Queryable)]
    struct Envelope {
        ticket: Option<Ticket>,
    }
    let good = Envelope::rule(|outer| {
        let inner = Envelope::rule(|_| outer.ticket.is_some());
        assert_eq!(inner.capture_error(), Some(CaptureError::ForeignCapture));
        outer.ticket.is_none()
    });
    assert_eq!(good.capture_error(), None);
}

#[test]
fn unwinding_a_nested_flat_capture_restores_the_pending_outer_expression() {
    type Pair = <(i64, i64) as Queryable>::Proxy;
    let plan = Ticket::plan().query(|outer| {
        let pending = (q!(|t: &TicketProxy| t.points > 12))(outer);
        let failure = std::panic::catch_unwind(|| {
            let _ = <(i64, i64)>::rule(|pair| -> linqr::explicit::Pred {
                let _ = (q!(|p: &Pair| p.1 > 0))(pair);
                std::panic::panic_any(41u32)
            });
        });
        assert_eq!(failure.unwrap_err().downcast_ref::<u32>(), Some(&41));
        pending
    });
    let data = tickets();
    assert_eq!(plan.on(&data).select(|t| t.id).all(), Ok(vec![2]));
}
