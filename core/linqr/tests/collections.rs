//! Standard collections as query sources and destinations: what is cloned, what is moved, what
//! is borrowed, and that the non-branching sort fast path keeps the meaning of branching closures.

use linqr::collections::MemSource;
use linqr::ir::{ExprNode, LogicalStage, OrderState, ValueKind};
use linqr::prelude::*;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

thread_local! {
    static CLONES: Cell<usize> = const { Cell::new(0) };
}

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Kind {
    Bug,
    Feature,
    Chore,
}

#[derive(Queryable, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Item {
    id: u64,
    name: String,
    done: bool,
    kind: Kind,
    weight: i64,
    rank: u64,
    note: Option<String>,
}

// `Clone` is written by hand so that every clone of a row is counted.
impl Clone for Item {
    fn clone(&self) -> Self {
        CLONES.with(|c| c.set(c.get() + 1));
        Item {
            id: self.id,
            name: self.name.clone(),
            done: self.done,
            kind: self.kind,
            weight: self.weight,
            rank: self.rank,
            note: self.note.clone(),
        }
    }
}

fn clones() -> usize {
    CLONES.with(Cell::get)
}

fn items() -> Vec<Item> {
    let mk = |id, name: &str, done, kind, weight, note: Option<&str>| Item {
        id,
        name: name.into(),
        done,
        kind,
        weight,
        rank: 10 - id,
        note: note.map(str::to_owned),
    };
    let data = vec![
        mk(1, "crash on save", false, Kind::Bug, 8, None),
        mk(2, "dark mode", false, Kind::Feature, 5, Some("ui")),
        mk(3, "bump deps", true, Kind::Chore, 1, None),
        mk(4, "slow search", false, Kind::Bug, 3, Some("perf")),
        mk(5, "export csv", true, Kind::Feature, 2, None),
    ];
    CLONES.with(|c| c.set(0));
    data
}

fn ids<'a>(rows: impl IntoIterator<Item = &'a Item>) -> Vec<u64> {
    rows.into_iter().map(|r| r.id).collect()
}

#[test]
fn borrowed_sources_yield_references_without_cloning_any_row() {
    let data = items();

    let open: Vec<&Item> = data
        .query(|i| !i.done)
        .order_by(|i| (i.weight, SortDir::Desc))
        .collect()
        .unwrap();
    assert_eq!(ids(open.iter().copied()), [1, 2, 4]);
    assert!(
        std::ptr::eq(open[0], &data[0]),
        "the result points into the source"
    );

    let heaviest: Option<&Item> = data
        .as_slice()
        .order_by(|i| (i.weight, SortDir::Desc))
        .first()
        .unwrap();
    assert_eq!(heaviest.map(|i| i.id), Some(1));

    let array: [Item; 2] = [data[1].clone(), data[2].clone()];
    let deque: VecDeque<Item> = data.iter().cloned().collect();
    CLONES.with(|c| c.set(0));
    let from_array: Vec<&Item> = array
        .query(q!(|i| i.kind == Kind::Feature))
        .collect()
        .unwrap();
    let from_deque: VecDeque<&Item> = deque
        .query(|i| i.note.is_some())
        .order_by(|i| i.id)
        .collect()
        .unwrap();
    let as_set: BTreeSet<&Item> = data.query(|i| i.done).collect().unwrap();
    let as_hash: HashSet<&Item> = data.query(|i| i.kind == Kind::Bug).collect().unwrap();
    assert_eq!(ids(from_array), [2]);
    assert_eq!(ids(from_deque), [2, 4]);
    assert_eq!(ids(as_set), [3, 5]);
    assert_eq!(as_hash.len(), 2);

    assert_eq!(data.query(|i| !i.done).count().unwrap(), 3);
    assert!(data.query(|i| i.weight > 7).exists().unwrap());
    assert_eq!(clones(), 0, "no query above cloned a row");
}

// Declared with `Queryable` and nothing else: not `Clone`, not `Copy`, not `PartialEq`, not `Debug`.
#[derive(Queryable)]
enum Level {
    Low,
    High,
}

#[derive(Queryable)]
struct Origin {
    region: String,
    level: Level,
}

#[derive(Queryable)]
struct Parcel {
    id: u64,
    label: String,
    fragile: bool,
    origin: Origin,
}

fn parcels() -> Vec<Parcel> {
    let mk = |id, label: &str, fragile, region: &str, level| Parcel {
        id,
        label: label.into(),
        fragile,
        origin: Origin {
            region: region.into(),
            level,
        },
    };
    vec![
        mk(1, "books", false, "north", Level::Low),
        mk(2, "glass", true, "south", Level::High),
        mk(3, "tools", false, "south", Level::High),
    ]
}

#[test]
fn an_entity_needs_no_trait_but_queryable() {
    let data = parcels();
    assert_eq!(Parcel::NAME, "Parcel");
    assert_eq!(
        Parcel::LEAVES,
        5,
        "the nested struct's columns are inlined without an attribute"
    );

    // Borrowed output, a `match` on the bare enum, and a path through the nested struct.
    let urgent: Vec<&Parcel> = data
        .query(q!(|p| match p.origin.level {
            Level::High => !p.fragile || p.origin.region == "south",
            Level::Low => false,
        }))
        .order_by(q!(|p| (p.origin.level, p.id)))
        .collect()
        .unwrap();
    assert_eq!(urgent.iter().map(|p| p.id).collect::<Vec<_>>(), [2, 3]);

    // Both frontends compare a bare enum without `PartialEq`.
    let by_macro: Vec<&Parcel> = data
        .query(q!(|p| p.origin.level == Level::High && p.fragile))
        .collect()
        .unwrap();
    let by_closure: Vec<&Parcel> = data
        .query(|p| p.origin.level == Level::High && p.fragile)
        .collect()
        .unwrap();
    assert_eq!(by_macro.len(), 1);
    assert!(std::ptr::eq(by_macro[0], by_closure[0]));

    // Owned rows from a borrowed source are rebuilt column by column: no `Clone` involved.
    let copies: Vec<Parcel> = data
        .query(|p| p.origin.region == "south")
        .order_by(|p| p.id)
        .collect()
        .unwrap();
    assert_eq!(copies.len(), 2);
    assert_eq!(
        (
            copies[0].id,
            copies[0].label.as_str(),
            copies[0].origin.region.as_str()
        ),
        (2, "glass", "south")
    );
    assert!(matches!(copies[1].origin.level, Level::High));
    assert_ne!(
        copies[0].label.as_ptr(),
        data[1].label.as_ptr(),
        "a copy owns its own text"
    );

    // An owned source moves: the surviving row's heap buffer is the original one.
    let buffer = data[2].label.as_ptr();
    let mut moved: Vec<Parcel> = data
        .into_source()
        .query(|p| !p.fragile)
        .order_by(|p| (p.id, SortDir::Desc))
        .collect()
        .unwrap();
    assert_eq!(moved.iter().map(|p| p.id).collect::<Vec<_>>(), [3, 1]);
    assert_eq!(moved[0].label.as_ptr(), buffer, "moved, not copied");

    assert_eq!(
        moved
            .retain_matching(|p| p.origin.region == "north")
            .unwrap(),
        1
    );
    let labels: Vec<String> = moved.select(|p| p.label).collect().unwrap();
    assert_eq!(labels, ["books"]);
}

#[test]
fn a_guarded_match_arm_selects_like_the_same_rust_match() {
    let mut data = parcels();
    data.push(Parcel {
        id: 4,
        label: "sand".into(),
        fragile: false,
        origin: Origin {
            region: "south".into(),
            level: Level::Low,
        },
    });

    // A guard on a variant, on an or-pattern and on a wildcard: a failed guard falls through.
    let picked: Vec<&Parcel> = data
        .query(q!(|p| match p.origin.level {
            Level::High if p.fragile => false,
            Level::Low | Level::High if p.origin.region == "north" => true,
            _ if p.id == 3 => true,
            _ => false,
        }))
        .order_by(|p| p.id)
        .collect()
        .unwrap();

    let expected: Vec<u64> = data
        .iter()
        .filter(|p| match p.origin.level {
            Level::High if p.fragile => false,
            Level::Low | Level::High if p.origin.region == "north" => true,
            _ if p.id == 3 => true,
            _ => false,
        })
        .map(|p| p.id)
        .collect();
    assert_eq!(expected, [1, 3]);
    assert_eq!(picked.iter().map(|p| p.id).collect::<Vec<_>>(), expected);
}

#[test]
fn an_owned_source_moves_surviving_rows_into_the_result() {
    let data = items();
    let open: Vec<Item> = data
        .into_source()
        .query(|i| !i.done)
        .order_by(|i| i.weight)
        .skip(1)
        .collect()
        .unwrap();
    assert_eq!(ids(&open), [2, 1]);

    let deque: VecDeque<Item> = items().into();
    CLONES.with(|c| c.set(0));
    let first_done: Option<Item> = deque
        .into_source()
        .query(q!(|i| i.done))
        .order_by(|i| (i.id, SortDir::Desc))
        .first()
        .unwrap();
    assert_eq!(first_done.map(|i| i.id), Some(5));

    let mut total = 0;
    for item in items()
        .into_source()
        .query(|i| i.kind != Kind::Chore)
        .all()
        .unwrap()
    {
        total += item.weight;
    }
    assert_eq!(total, 18);
    assert_eq!(
        clones(),
        0,
        "filtering, sorting, windowing and iterating moved every row"
    );
}

#[test]
fn sets_and_maps_are_sources_and_report_their_order() {
    let data = items();
    let hash_set: HashSet<Item> = data.iter().cloned().collect();
    let tree_set: BTreeSet<Item> = data.iter().cloned().collect();
    let hash_map: HashMap<u64, Item> = data.iter().map(|i| (i.id, i.clone())).collect();
    let tree_map: BTreeMap<String, Item> =
        data.iter().map(|i| (i.name.clone(), i.clone())).collect();
    CLONES.with(|c| c.set(0));

    // A hash-based source has no order of its own, so a deterministic result needs a total sort.
    let from_hash_set: Vec<&Item> = hash_set
        .query(|i| !i.done)
        .order_by(|i| i.id)
        .collect()
        .unwrap();
    let from_hash_map: Vec<&Item> = hash_map
        .query(|i| !i.done)
        .order_by(|i| i.id)
        .collect()
        .unwrap();
    assert_eq!(ids(from_hash_set), [1, 2, 4]);
    assert_eq!(ids(from_hash_map), [1, 2, 4]);

    // Ordered collections iterate deterministically: by `Ord` for the set, by key for the map.
    let from_tree_set: Vec<&Item> = tree_set.query(|i| i.done).collect().unwrap();
    let from_tree_map: Vec<&Item> = tree_map.query(|i| !i.done).take(2).collect().unwrap();
    assert_eq!(ids(from_tree_set), [3, 5]);
    assert_eq!(
        ids(from_tree_map),
        [1, 2],
        "map values in key order: 'crash on save', 'dark mode'"
    );
    assert_eq!(clones(), 0);

    fn order<S: MemSource>(_: S) -> OrderState {
        S::ORDER
    }
    assert_eq!(order(&hash_set), OrderState::UnorderedBag);
    assert_eq!(order(&hash_map), OrderState::UnorderedBag);
    assert_eq!(order(&tree_set), OrderState::TotalOrder);
    assert_eq!(order(&tree_map), OrderState::TotalOrder);
    assert_eq!(order(&data), OrderState::TotalOrder);

    // The plan reports a window whose rows depend on an order the source does not have.
    let windowed = Item::plan().query(|i| !i.done).take(2);
    assert!(windowed.has_nondeterministic_window(OrderState::UnorderedBag));
    assert!(!windowed.has_nondeterministic_window(OrderState::TotalOrder));
    assert!(
        !Item::plan()
            .order_by(|i| i.id)
            .take(2)
            .has_nondeterministic_window(OrderState::UnorderedBag)
    );
}

#[test]
fn every_standard_container_is_a_destination() {
    let data = items();
    let names: VecDeque<String> = data
        .order_by(|i| i.id)
        .take(2)
        .select(|i| i.name)
        .collect()
        .unwrap();
    let kinds: BTreeSet<Kind> = data.select(|i| i.kind).collect().unwrap();
    let weights: HashSet<i64> = data
        .query(|i| i.done)
        .select(q!(|i| i.weight))
        .collect()
        .unwrap();
    let by_id: BTreeMap<u64, String> = data
        .query(|i| i.kind == Kind::Bug)
        .select(|i| (i.id, i.name))
        .collect()
        .unwrap();
    let done_by_id: HashMap<u64, bool> = data.select(|i| (i.id, i.done)).collect().unwrap();
    let owned_set: BTreeSet<Item> = data.query(|i| i.done).collect().unwrap();

    assert_eq!(names, ["crash on save", "dark mode"]);
    assert_eq!(
        kinds.into_iter().collect::<Vec<_>>(),
        [Kind::Bug, Kind::Feature, Kind::Chore]
    );
    assert_eq!(weights, HashSet::from([1, 2]));
    assert_eq!(
        by_id,
        BTreeMap::from([
            (1, "crash on save".to_string()),
            (4, "slow search".to_string())
        ])
    );
    // Choosing a map keeps the last value for each key in the requested order.
    let latest: BTreeMap<Kind, u64> = data
        .order_by(|i| i.id)
        .select(|i| (i.kind, i.id))
        .collect()
        .unwrap();
    assert_eq!(latest[&Kind::Bug], 4);
    assert_eq!(latest[&Kind::Feature], 5);
    assert_eq!(done_by_id.len(), 5);
    assert!(done_by_id[&3] && !done_by_id[&1]);
    assert_eq!(ids(&owned_set), [3, 5]);
}

#[test]
fn projected_rows_can_be_iterated_without_cloning_source_rows() {
    let data = items();
    let total: i64 = data
        .query(|i| !i.done)
        .select(|i| i.weight)
        .all()
        .unwrap()
        .into_iter()
        .sum();
    let longest = data
        .select(|i| (i.id, i.name))
        .all()
        .unwrap()
        .into_iter()
        .max_by_key(|(_, name)| name.len())
        .map(|(id, _)| id);
    let mut it = data
        .order_by(|i| i.id)
        .select(q!(|i| i.weight * 10))
        .all()
        .unwrap()
        .into_iter();
    assert_eq!(total, 16);
    assert_eq!(longest, Some(1));
    assert_eq!((it.next(), it.len()), (Some(80), 4));
    assert_eq!(clones(), 0, "projections read the rows in place");
}

#[test]
fn retain_matching_filters_in_place_and_counts_removals() {
    let mut list = items();
    assert_eq!(list.retain_matching(|i| !i.done).unwrap(), 2);
    assert_eq!(ids(&list), [1, 2, 4]);
    assert_eq!(
        list.retain_matching(q!(|i| i.kind == Kind::Bug && i.weight >= 5))
            .unwrap(),
        2
    );
    assert_eq!(ids(&list), [1]);

    let mut deque: VecDeque<Item> = items().into();
    let mut set: HashSet<Item> = items().into_iter().collect();
    CLONES.with(|c| c.set(0));
    assert_eq!(deque.retain_matching(|i| i.note.is_none()).unwrap(), 2);
    assert_eq!(set.retain_matching(|i| i.name.len() > 9usize).unwrap(), 2);
    assert_eq!(ids(&deque), [1, 3, 5]);
    assert_eq!(set.len(), 3);
    assert_eq!(clones(), 0);
}

#[test]
fn one_detached_plan_applies_to_every_in_memory_source() {
    let data = items();
    let spec: Plan<Item> = Item::plan()
        .query(|i| !i.done)
        .order_by(|i| ((i.kind, SortDir::Desc), i.id))
        .take(2);
    let set: BTreeSet<Item> = data.iter().cloned().collect();
    let map: HashMap<u64, Item> = data.iter().map(|i| (i.id, i.clone())).collect();

    let from_vec: Vec<&Item> = spec.on(&data).collect().unwrap();
    let from_slice: Vec<Item> = spec.on(data.as_slice()).collect().unwrap();
    let from_set: Vec<&Item> = spec.on(&set).collect().unwrap();
    let from_map: Vec<&Item> = spec.on(&map).collect().unwrap();
    let from_owned: Vec<Item> = spec.on(data.clone().into_source()).collect().unwrap();
    for got in [
        ids(from_vec),
        ids(&from_slice),
        ids(from_set),
        ids(from_map),
        ids(&from_owned),
    ] {
        assert_eq!(got, [2, 1]);
    }

    // A plan can also extend a query that already has stages.
    let heavy_first: Vec<&Item> = data.query(|i| i.weight >= 5).then(&spec).collect().unwrap();
    assert_eq!(ids(heavy_first), [2, 1]);
    assert_eq!(
        spec.stages().len(),
        3,
        "applying a plan leaves it unchanged"
    );
}

#[test]
fn the_sort_fast_path_does_not_change_what_a_branching_closure_means() {
    let data = items();

    // Both branches are column handles, so the result type alone looks like "plain columns".
    // The closure still depends on a native field, and capture has to notice.
    let branching = Item::plan().order_by(|i| (if i.done { i.id } else { i.rank }, i.id));
    let explicit = Item::plan().order_by(q!(|i| (if i.done { i.id } else { 0 }, i.id)));
    let plain = Item::plan().order_by(|i| (i.weight, i.id));

    let sort_key = |plan: &Plan<Item>| match &plan.stages()[0] {
        LogicalStage::Sort(keys) => plan.arena().node(keys[0].expr).clone(),
        other => panic!("expected a sort stage, got {other:?}"),
    };
    assert!(
        matches!(sort_key(&branching), ExprNode::CaseWhen { .. }),
        "a branch on `done` is a CASE"
    );
    assert!(matches!(sort_key(&explicit), ExprNode::CaseWhen { .. }));
    assert!(
        matches!(sort_key(&plain), ExprNode::Field(_)),
        "a plain column stays a column"
    );

    let rows: Vec<&Item> = explicit.on(&data).collect().unwrap();
    assert_eq!(ids(rows), [1, 2, 4, 3, 5]);
}

#[test]
fn every_expression_node_carries_its_type() {
    let plan = Item::plan()
        .query(|i| i.kind >= Kind::Feature && i.note != Some("ui") && i.weight * 2 > 3)
        .order_by(|i| (i.kind, i.name));
    let arena = plan.arena();
    let ty_of = |want: fn(&ExprNode) -> bool| {
        let at = arena
            .nodes()
            .iter()
            .position(|n| want(&n.op))
            .expect("node present");
        arena.nodes()[at].ty
    };

    let kind = ty_of(|n| matches!(n, ExprNode::Field(f) if *f == Item::F_KIND));
    assert_eq!(
        kind.enum_meta().unwrap().variants,
        ["Bug", "Feature", "Chore"]
    );
    assert_eq!(kind.enum_meta().unwrap().rank("Chore"), Some(2));
    assert!(!kind.nullable);

    let note = ty_of(|n| matches!(n, ExprNode::Field(f) if *f == Item::F_NOTE));
    assert_eq!((note.kind, note.nullable), (ValueKind::Str, true));

    let product = ty_of(|n| matches!(n, ExprNode::Arith(..)));
    assert_eq!((product.kind, product.nullable), (ValueKind::I64, false));

    for node in arena.nodes() {
        if matches!(
            node.op,
            ExprNode::Cmp(..) | ExprNode::And(_) | ExprNode::NeNullable(..)
        ) {
            assert_eq!((node.ty.kind, node.ty.nullable), (ValueKind::Bool, false));
        }
    }
}

#[test]
fn retain_matching_leaves_each_collection_intact_when_a_predicate_fails() {
    let mut list = vec![2i64, 0, 4];
    let mut deque = VecDeque::from([2i64, 0, 4]);
    let mut set = HashSet::from([2i64, 0, 4]);

    let error = Err(EvalError::DivisionByZero);
    assert_eq!(list.retain_matching(q!(|n| 1 / *n > 0)), error);
    assert_eq!(deque.retain_matching(q!(|n| 1 / *n > 0)), error);
    assert_eq!(set.retain_matching(q!(|n| 1 / *n > 0)), error);
    assert_eq!(list, [2, 0, 4]);
    assert_eq!(deque, [2, 0, 4]);
    assert_eq!(set, HashSet::from([2, 0, 4]));
}

#[derive(Queryable, Clone, Debug, PartialEq, Eq, Hash)]
struct IgnoredMember {
    id: i64,
    #[linqr(ignore)]
    note: String,
}
#[derive(Queryable, Clone, Debug, PartialEq, Eq, Hash)]
struct SkippedMember {
    id: i64,
    #[linqr(skip)]
    note: String,
}

#[test]
fn hash_set_retains_actual_members_and_restores_them_on_error() {
    macro_rules! check {
        ($member:ident) => {{
            let member = |id, note: &str| $member {
                id,
                note: note.into(),
            };
            let mut set = HashSet::from([member(1, "local")]);
            assert_eq!(set.retain_matching(|t| t.id > 1), Ok(1));
            assert!(set.is_empty());
            set.extend([member(1, "local"), member(1, "")]);
            assert_eq!(set.retain_matching(|t| t.id > 1), Ok(2));
            assert!(set.is_empty());
            set.extend([member(1, "keep"), member(2, "drop"), member(0, "boom")]);
            let before = set.clone();
            assert_eq!(
                set.retain_matching(q!(|t| 10 / t.id > 0)),
                Err(linqr::EvalError::DivisionByZero)
            );
            assert_eq!(set, before);
            // Force extraction before division fails irrespective of hash iteration order.
            let last = set.iter().last().unwrap().id;
            assert_eq!(
                set.retain_matching(q!(|t| 1 / (t.id - last) > 10)),
                Err(linqr::EvalError::DivisionByZero)
            );
            assert_eq!(set, before);
        }};
    }
    check!(IgnoredMember);
    check!(SkippedMember);
}
