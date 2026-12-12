use linqr::prelude::*;
use linqr_verify::{Proof::*, Satisfiability::*, Verify, Witness};

#[derive(Queryable)]
struct Ticket {
    open: bool,
    points: i64,
    rank: i8,
    owner: Option<i64>,
    time: u64,
}

#[test]
fn changes_have_an_executable_witness() {
    let urgent = Ticket::filter(|t| t.open && t.points >= 8);
    let critical = Ticket::filter(q!(|t| t.open && t.points >= 13));
    assert_eq!(critical.is_subset_of(&urgent), Proven);
    let Counterexample(w) = urgent.is_subset_of(&critical) else {
        panic!()
    };
    assert_eq!(
        w,
        Witness(vec![
            (vec!["open"], Scalar::Bool(true)),
            (vec!["points"], Scalar::I64(8))
        ])
    );
    let change = urgent.compare(&critical);
    assert_eq!(change.added, Unsatisfiable);
    assert_eq!(change.removed, Satisfiable(w));
    assert_eq!(urgent.is_disjoint(&Ticket::filter(|t| !t.open)), Proven);
    assert_eq!(
        Ticket::filter(|t| t.points > 10 && t.points < 11).is_satisfiable(),
        Unsatisfiable
    );
    assert_eq!(
        Ticket::filter(|t| t.points > i64::MAX).is_satisfiable(),
        Unsatisfiable
    );
    assert_eq!(
        Ticket::filter(|t| t.time > u64::MAX).is_satisfiable(),
        Unsatisfiable
    );
    assert_eq!(
        Ticket::filter(|t| t.owner == None).is_satisfiable(),
        Satisfiable(Witness(vec![(vec!["owner"], Scalar::Null)]))
    );
    assert_eq!(
        Ticket::filter(|t| t.points + 1 > 0).is_satisfiable(),
        linqr_verify::Satisfiability::Unknown
    );
}

#[test]
fn every_i8_threshold_agrees_with_exhaustive_rust() {
    let over = q!(Ticket => |t, k: i8| t.rank > k);
    for k in i8::MIN..=i8::MAX {
        let answer = over(k).is_satisfiable();
        assert_eq!(
            matches!(answer, Satisfiable(_)),
            (i8::MIN..=i8::MAX).any(|n| n > k)
        );
        assert!(!matches!(answer, linqr_verify::Satisfiability::Unknown));
    }
}
