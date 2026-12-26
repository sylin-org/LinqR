#![forbid(unsafe_code)]
use linqr_stream::{CompleteSnapshot as Snapshot, KeyedChange, KeyedError, KeyedView};

#[test]
fn only_baseline_presentation_changes() {
    let mut ordered = KeyedView::preserving_baseline_order(3);
    let mut default = KeyedView::new(3);
    let initial = vec![(3, 90), (1, 80), (2, 60)];
    assert_eq!(
        ordered.reset(Snapshot::new(initial.clone())).unwrap(),
        KeyedChange::Baseline(initial.clone())
    );
    assert_eq!(
        default.reset(Snapshot::new(initial)).unwrap(),
        KeyedChange::Baseline(vec![(1, 80), (2, 60), (3, 90)])
    );
    for rows in [
        vec![(1, 80), (2, 60), (3, 90)],
        vec![(4, 99), (2, 85)],
        vec![],
    ] {
        assert_eq!(
            ordered.refresh(Snapshot::new(rows.clone())).unwrap(),
            default.refresh(Snapshot::new(rows)).unwrap()
        );
    }
}
#[test]
fn refuses_bad_baselines_before_emission_and_preserves_mode() {
    let mut view = KeyedView::preserving_baseline_order(2);
    assert!(matches!(
        view.refresh(Snapshot::new(vec![(1, 2), (1, 3)])),
        Err(KeyedError::DuplicateKey)
    ));
    assert!(matches!(
        view.refresh(Snapshot::new(vec![(1, 2), (2, 3), (3, 4)])),
        Err(KeyedError::CapacityExceeded { max_rows: 2 })
    ));
    assert!(!view.has_baseline());
    let valid = vec![(2, 2), (1, 3)];
    assert_eq!(
        view.reset(Snapshot::new(valid.clone())).unwrap(),
        KeyedChange::Baseline(valid)
    );
    let mut singleton = KeyedView::preserving_baseline_order(2);
    assert!(matches!(
        singleton.reset(Snapshot::new(vec![(Vec::<i64>::new(), 1), (vec![], 2)])),
        Err(KeyedError::DuplicateKey)
    ));
}
