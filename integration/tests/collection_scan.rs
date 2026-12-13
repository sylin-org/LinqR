//! In-memory scans compared with the independent stage-by-stage evaluator.
use linqr::prelude::*;
use proptest::prelude::*;

// Exercise several 64-row blocks and compare stage errors as well as successful results.
#[derive(Queryable)]
struct ScanRow {
    id: u64,
    open: bool,
    points: i64,
    divisor: i64,
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(150))]
    #[test]
    fn collection_scan_matches_the_sequential_evaluator(
        len in 0usize..260, phase in 0usize..23, bad in 0usize..300, large in 0usize..300,
        ops in prop::collection::vec((0u8..10, 0usize..140), 0..9),
    ) {
        let rows: Vec<_> = (0..len).map(|i| ScanRow {
            id: i as u64, open: (i + phase) % 4 != 0,
            points: if i == large { i64::MAX } else { ((7*i + phase) % 19) as i64 - 5 },
            divisor: if i == bad { 0 } else { 1 },
        }).collect();
        let mut plan = ScanRow::plan();
        for (op, n) in ops {
            let threshold = (n % 16) as i64 - 4;
            let first_id = n as u64;
            plan = match op {
                0 => plan.query(|r| r.open && r.points >= threshold),
                1 => plan.query(q!(|r| !r.open || r.points < threshold)),
                2 => plan.skip(n),
                3 => plan.take(n),
                4 => plan.order_by(|r| r.points.desc()),
                5 => plan.query(q!(|r| 1 / r.divisor > 0)),
                6 => plan.query(q!(|r| r.points + 1 > threshold)),
                7 => plan.order_by(q!(|r| 1 / r.divisor)),
                8 => plan.query(|r| r.points > 20),
                _ => plan.query(q!(|r| r.id >= first_id)),
            };
        }
        let reference = linqr::ir::eval_unfused_items(None, &plan, rows.iter().collect());
        prop_assert_eq!(rows.apply(&plan).count().run(), reference.as_ref().map(Vec::len).map_err(Clone::clone));
        let prefix = linqr::ir::eval_unfused_items(None, &plan.clone().take(1), rows.iter().collect());
        prop_assert_eq!(rows.apply(&plan).exists().run(), prefix.map(|v| !v.is_empty()));
        let ids = rows.apply(&plan).select(|r| r.id).all().run();
        prop_assert_eq!(ids, reference.map(|v| v.iter().map(|r| r.id).collect::<Vec<_>>()));
        let mut sum = 0i128;
        let expected = linqr::ir::visit_unfused_items(None, &plan, rows.iter().collect(), |r| {
            sum += i128::from(r.points);
            Ok(())
        }).and_then(|()| i64::try_from(sum).map_err(|_| EvalError::ArithmeticOverflow));
        prop_assert_eq!(rows.apply(&plan).sum(|r| r.points).run(), expected);
    }
}
