use linqr::prelude::*;
use linqr_edition_2021::{Repeated, Ticket, Todo};

fn assemble<T: DeclaredPolicy>(parts: &[Policy<T>]) -> Result<Policy<T>, RuleError> {
    parts
        .iter()
        .try_fold(T::declared_policy()?, |p, next| p.and(next))
}

#[test]
fn generic_and_concrete_callers_enforce_the_same_declaration() -> Result<(), RuleError> {
    let invalid = Ticket {
        assigned: true,
        owner: None,
    };
    assert!(!invalid.valid_assignment());
    assert!(Policy::<Ticket>::new().is_empty());
    for policy in [Ticket::declared_policy()?, assemble::<Ticket>(&[])?] {
        assert_eq!(policy.len(), 1);
        assert_eq!(policy.explain(&invalid)[0].code, "assigned_has_owner");
        assert!(policy.validate(&invalid).is_err());
    }
    assert!(assemble::<Todo>(&[])?.is_empty());
    let rows = vec![
        invalid,
        Ticket {
            assigned: false,
            owner: None,
        },
    ];
    assert_eq!(rows.query(|t| t.valid_assignment()).count().unwrap(), 1);
    assert_eq!(rows.query(q!(|t| t.valid_assignment())).count().unwrap(), 1);
    Ok(())
}

#[test]
fn duplicate_declarations_and_contributions_are_fallible() -> Result<(), RuleError> {
    assert!(matches!(
        assemble::<Repeated>(&[]),
        Err(RuleError::DuplicatePredicate)
    ));
    let code = Policy::<Ticket>::new().warn("assigned_has_owner", "", |t| t.assigned)?;
    assert!(matches!(assemble(&[code]), Err(RuleError::DuplicateCode)));
    let same = Policy::<Ticket>::new().must("second", "", |t| t.valid_assignment())?;
    assert!(matches!(
        assemble(&[same]),
        Err(RuleError::DuplicatePredicate)
    ));
    assert_eq!(assemble::<Ticket>(&[])?.len(), 1);
    Ok(())
}

#[test]
fn duplicate_code_in_one_block_returns_an_error() {
    #[derive(Queryable)]
    struct Ticket {
        points: i64,
    }

    #[rules]
    impl Ticket {
        #[must("DUP")]
        fn positive(&self) -> bool {
            self.points > 0
        }

        #[should("DUP")]
        fn small(&self) -> bool {
            self.points < 8
        }
    }

    assert!(matches!(
        Ticket::declared_policy(),
        Err(RuleError::DuplicateCode)
    ));
    let row = Ticket { points: 1 };
    assert!(row.positive() && row.small());
}

#[test]
#[allow(deprecated)]
fn legacy_constructors_keep_their_distinct_behavior() {
    assert_eq!(Ticket::policy().len(), 1);
    assert!(<Ticket as PolicyExt>::policy().is_empty());
}

#[test]
fn bare_invariants_use_method_codes_and_preserve_severity() -> Result<(), RuleError> {
    use linqr_edition_2021::Estimate;
    let policy = assemble::<Estimate>(&[])?;
    let invalid = Estimate { points: 0 };
    let large = Estimate { points: 13 };
    assert_eq!(policy.len(), 3);
    assert!(policy.validate(&invalid).is_err());
    let required = &policy.explain(&invalid)[0];
    assert_eq!(required.code, "positive");
    assert_eq!(required.description, "Points must be positive.");
    assert_eq!(required.severity, RuleSeverity::Must);
    assert!(policy.validate(&large).is_ok());
    let warnings = policy.explain(&large);
    assert_eq!(warnings.len(), 2);
    assert_eq!(warnings[0].code, "sized");
    assert_eq!(warnings[0].description, "Rule sized");
    assert_eq!(warnings[0].severity, RuleSeverity::Warn);
    assert_eq!(warnings[1].code, "TARGET");
    assert_eq!(warnings[1].description, "Aim for five");
    assert!(!invalid.positive() && !large.sized() && !large.target());
    assert_eq!(
        vec![invalid, large]
            .query(|x| x.positive())
            .count()
            .unwrap(),
        1
    );
    Ok(())
}
