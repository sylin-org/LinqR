use linqr::prelude::*;
use linqr_live::mongo as live;
use linqr_store::StorageError;

#[derive(Queryable)]
struct Line {
    id: i64,
    unit_price: i64,
    quantity: i64,
}

fn line_value(rate: i64) -> impl Fn(&ProxyOf<Line>) -> Val<i64> {
    move |line| line.unit_price * line.quantity * rate
}

fn explicit_line_value(rate: i64) -> impl Fn(&ProxyOf<Line>) -> Q<Ex<i64>> {
    q!(Line => move |line| line.unit_price * line.quantity * rate)
}

fn seed() -> Vec<Line> {
    vec![
        Line {
            id: 2,
            unit_price: 11,
            quantity: 3,
        },
        Line {
            id: 1,
            unit_price: 7,
            quantity: 2,
        },
    ]
}

fn cancelling_seed() -> Vec<Line> {
    vec![
        Line {
            id: 1,
            unit_price: i64::MAX,
            quantity: 1,
        },
        Line {
            id: 2,
            unit_price: 1,
            quantity: 1,
        },
        Line {
            id: 3,
            unit_price: -1,
            quantity: 1,
        },
    ]
}

fn overflowing_seed() -> Vec<Line> {
    vec![
        Line {
            id: 1,
            unit_price: i64::MAX,
            quantity: 1,
        },
        Line {
            id: 2,
            unit_price: 2,
            quantity: 1,
        },
        Line {
            id: 3,
            unit_price: -1,
            quantity: 1,
        },
    ]
}

#[test]
fn named_scalar_projects_and_sums_on_vec_with_current_parameters() -> Result<(), EvalError> {
    let lines = seed();
    for rate in [2, -1, 2] {
        let named = line_value(rate);
        let explicit = explicit_line_value(rate);
        let expected = [14 * rate, 33 * rate];
        assert_eq!(lines.order_by(|l| l.id).select(&named).all().run()?, expected);
        assert_eq!(
            lines.order_by(|l| l.id).select(&explicit).all().run()?,
            expected
        );
        assert_eq!(lines.sum(&named).run()?, 47 * rate);
        assert_eq!(lines.sum(&explicit).run()?, 47 * rate);
        assert_eq!(lines.sum(|l| l.unit_price * l.quantity * rate).run()?, 47 * rate);
    }
    let cancelling = cancelling_seed();
    assert_eq!(cancelling.sum(line_value(1)).run()?, i64::MAX);
    let lines = overflowing_seed();
    assert_eq!(lines.sum(line_value(1)).run(), Err(EvalError::ArithmeticOverflow));
    assert_eq!(
        lines.sum(explicit_line_value(1)).run(),
        Err(EvalError::ArithmeticOverflow)
    );
    Ok(())
}

#[test]
fn named_scalar_projects_and_sums_on_mongodb_with_current_parameters() -> Result<(), StorageError> {
    let Some(db) = live::database() else {
        return Ok(());
    };
    let scratch = live::Scratch::seeded(db, &seed())?;
    let lines = &scratch.0;
    for rate in [2, -1, 2] {
        let named = line_value(rate);
        let explicit = explicit_line_value(rate);
        let expected = [14 * rate, 33 * rate];
        assert_eq!(lines.order_by(|l| l.id).select(&named).all().run()?, expected);
        assert_eq!(
            lines.order_by(|l| l.id).select(&explicit).all().run()?,
            expected
        );
        assert_eq!(lines.sum(&named).run()?, 47 * rate);
        assert_eq!(lines.sum(&explicit).run()?, 47 * rate);
        assert_eq!(lines.sum(|l| l.unit_price * l.quantity * rate).run()?, 47 * rate);
    }
    let cancel_scratch = live::Scratch::seeded(db, &cancelling_seed())?;
    assert_eq!(
        (&cancel_scratch.0).order_by(|l| l.id).sum(line_value(1)).run()?,
        i64::MAX
    );

    let scratch = live::Scratch::seeded(db, &overflowing_seed())?;
    let lines = &scratch.0;
    assert!(matches!(
        lines.order_by(|l| l.id).sum(line_value(1)).run(),
        Err(StorageError::Eval(EvalError::ArithmeticOverflow))
    ));
    assert!(matches!(
        lines.order_by(|l| l.id).sum(explicit_line_value(1)).run(),
        Err(StorageError::Eval(EvalError::ArithmeticOverflow))
    ));
    Ok(())
}
