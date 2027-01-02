//! Compare the request order with a linear search independent of the scalar index.
use super::algebra_config;
use linqr::prelude::*;
use proptest::prelude::*;

#[derive(Queryable)]
struct Item {
    id: i64,
    active: bool,
}

proptest! {
    #![proptest_config(algebra_config())]

    #[test]
    fn lookup_matches_distinct_requests_including_gaps(
        requested in prop::collection::vec(0_i64..16, 0..36),
        visible in any::<u16>(),
        active in any::<u16>(),
    ) {
        let mut expected = Vec::new();
        for &id in &requested {
            if !expected.contains(&id) {
                expected.push(id);
            }
        }
        let missing: Vec<_> = expected.iter().copied().filter(|id| visible & (1 << id) == 0).collect();
        let matches: Vec<_> = expected.iter().copied().filter(|id| visible & active & (1 << id) != 0).collect();
        // The source returns rows in a different order from the request.
        let rows = (0_i64..16).rev()
            .filter(|id| requested.contains(id) && visible & (1 << id) != 0)
            .map(|id| Item { id, active: active & (1 << id) != 0 });
        let found = Lookup::try_new(&requested, rows).unwrap();
        prop_assert_eq!(found.missing_keys().copied().collect::<Vec<_>>(), &missing[..]);
        prop_assert_eq!(found.query(|e| e.value.is_none()).select(|e| e.key).all().unwrap(), &missing[..]);
        prop_assert_eq!(found.query(q!(|e| e.value.is_none())).select(q!(|e| e.key)).all().unwrap(), &missing[..]);
        prop_assert_eq!(found.query(|e| e.value.is_some_and(|v| v.active)).select(|e| e.key).all().unwrap(), &matches[..]);
        prop_assert_eq!(found.query(q!(|e| e.value.is_some_and(|v| v.active))).select(q!(|e| e.key)).all().unwrap(), &matches[..]);
        prop_assert_eq!(found.into_source().select(|e| e.key).all().unwrap(), expected);
    }
}
