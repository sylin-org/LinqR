//! Grouping over in-memory sources: a group is a key and its members, a destination or a
//! projection decides what is built from it, and both frontends mean the same thing.

use linqr::prelude::*;
use std::collections::{BTreeMap, HashMap, VecDeque};

// Bare declarations: the key types below have no `Eq`, `Hash` or `Ord`.
#[derive(Queryable)]
enum Stage {
    Draft,
    Review,
    Live,
}

#[derive(Queryable)]
struct Post {
    id: u64,
    author: u64,
    stage: Stage,
    pinned: bool,
    words: i64,
    editor: Option<u64>,
    score: Option<i64>,
}

#[derive(Queryable)]
struct Note {
    id: u64,
    shelf: u64,
    text: String,
}

fn post(id: u64, author: u64, stage: Stage, pinned: bool, words: i64, editor: Option<u64>, score: Option<i64>) -> Post {
    Post { id, author, stage, pinned, words, editor, score }
}

fn seed() -> Vec<Post> {
    vec![
        post(1, 7, Stage::Live, false, 300, Some(1), Some(4)),
        post(2, 3, Stage::Draft, false, 120, None, None),
        post(3, 7, Stage::Review, true, 800, Some(2), Some(-2)),
        post(4, 9, Stage::Live, false, 50, None, None),
        post(5, 3, Stage::Live, true, 640, Some(1), Some(9)),
        post(6, 7, Stage::Draft, false, 10, None, Some(1)),
    ]
}

#[test]
fn whole_query_summary_scans_once_and_counts_nulls() {
    use linqr::collections::MemSource;
    use std::cell::Cell;

    struct Visited<'a> {
        posts: &'a [Post],
        passes: &'a Cell<usize>,
        visits: &'a Cell<usize>,
    }
    impl LinqSource for Visited<'_> {
        type Entity = Post;
        type Family = linqr::InMemory;
    }
    impl<'a> MemSource for Visited<'a> {
        type Item = &'a Post;
        const ORDER: OrderState = OrderState::TotalOrder;

        fn try_visit_until(self, mut visit: impl FnMut(Self::Item) -> Result<bool, EvalError>) -> Result<(), EvalError> {
            self.passes.set(self.passes.get() + 1);
            for post in self.posts {
                self.visits.set(self.visits.get() + 1);
                if !visit(post)? { break; }
            }
            Ok(())
        }

        fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
            panic!("a summary without ordering does not need to materialize the input")
        }
    }

    let posts = seed();
    let passes = Cell::new(0);
    let visits = Cell::new(0);
    let source = Visited { posts: &posts, passes: &passes, visits: &visits };
    let result = source.query(|p| p.words >= 100).skip(1).take(2)
        .summarize(|g| (g.count(), g.sum(|p| p.score)))
        .run();
    assert_eq!(result, Ok((2, -2)));
    assert_eq!(passes.get(), 1);
    assert_eq!(visits.get(), 3);
    assert_eq!(Vec::<Post>::new().summarize(|g| (g.count(), g.sum(|p| p.score))).run(), Ok((0, 0)));
    assert_eq!(posts.query(|p| p.id == 2).summarize(|g| (g.count(), g.sum(|p| p.score))).run(), Ok((1, 0)));

    assert_eq!(
        posts.query(|p| p.pinned).select(|p| p.words).summarize(|g| (g.count(), g.sum(|p| *p + 1))).run(),
        Ok((2, 1442)),
    );
    let plan = Post::plan().query(|p| p.pinned).select(|p| p.words);
    assert_eq!(posts.apply(&plan).summarize(|g| (g.count(), g.sum(|p| *p))).run(), Ok((2, 1440)));
    let mut changed = seed();
    changed[2].words = -8;
    assert_eq!(changed.apply(&plan).summarize(|g| (g.count(), g.sum(|p| *p))).run(), Ok((2, 632)));
}

#[test]
fn direct_sums_preserve_the_selected_population_and_wide_integer_domain() {
    let mut posts: Vec<_> = (0..130)
        .map(|id| {
            post(
                id,
                0,
                Stage::Live,
                matches!(id, 0 | 64 | 129),
                42,
                None,
                None,
            )
        })
        .collect();
    posts[0].words = i64::MAX;
    posts[64].words = 1;
    posts[129].words = -1;
    posts[0].author = u64::MAX;
    posts[1].author = 1;
    let selected = Post::plan().query(|p| p.pinned);
    let summary = selected
        .clone()
        .summarize(|g| (g.count(), g.sum(|p| p.words)));
    let refs: Vec<_> = posts.iter().collect();
    assert_eq!(posts.exec(&summary).run(), Ok((3, i64::MAX)));
    assert_eq!(refs.exec(&summary).run(), Ok((3, i64::MAX)));
    assert_eq!(
        posts.apply(&selected).sum(q!(|p| p.author)).run(),
        Ok(u64::MAX)
    );
    assert_eq!(
        posts.query(|p| p.id < 2).sum(|p| p.author).run(),
        Err(EvalError::ArithmeticOverflow)
    );
    assert_eq!(posts.query(|p| p.words < 0).sum(|p| p.words).run(), Ok(-1));
    assert_eq!(
        posts.apply(&selected).take(2).sum(|p| p.words).run(),
        Err(EvalError::ArithmeticOverflow)
    );
    assert_eq!(posts.apply(&selected).skip(1).sum(|p| p.words).run(), Ok(0));
}

#[test]
fn whole_query_summary_uses_associative_integer_sum() {
    let mut posts = seed();
    let posts = &mut posts[..3];
    for (post, score) in posts.iter_mut().zip([i64::MAX, 1, -1]) {
        post.score = Some(score);
    }
    assert_eq!(
        (&*posts).order_by(|p| p.id).summarize(|g| (g.count(), g.sum(q!(|p| p.score)))).run(),
        Ok((3, i64::MAX)),
    );
    assert_eq!(
        (&*posts).order_by(|p| (p.id, SortDir::Desc)).summarize(|g| (g.count(), g.sum(q!(|p| p.score)))).run(),
        Ok((3, i64::MAX)),
    );
    assert_eq!(
        (&posts[..2]).order_by(|p| p.id).summarize(|g| (g.count(), g.sum(q!(|p| p.score)))).run(),
        Err(EvalError::ArithmeticOverflow),
    );
    assert_eq!(
        (&posts[..2]).order_by(|p| (p.id, SortDir::Desc)).summarize(|g| (g.count(), g.sum(q!(|p| p.score)))).run(),
        Err(EvalError::ArithmeticOverflow),
    );
}

#[test]
fn whole_query_arithmetic_binds_current_parameters_and_preserves_operand_order() {
    let posts = seed();
    let plan = Post::plan().query(|p| p.pinned);
    let summary = |base| posts.apply(&plan)
        .summarize(|g| (g.count(), g.sum(q!(|p| base - p.words))))
        .run();
    assert_eq!(summary(1_000i64), Ok((2, 560)));
    assert_eq!(summary(25), Ok((2, -1_390)));
    assert_eq!(summary(i64::MIN), Err(EvalError::ArithmeticOverflow));

    let zero = 0i64;
    let divide = |p: &ProxyOf<Post>| q!(Post => |p| p.words / zero)(p);
    assert_eq!(posts.apply(&plan).sum(divide).run(), Err(EvalError::DivisionByZero));
    assert_eq!(posts.apply(&plan).take(0).sum(divide).run(), Ok(0));
}

fn ids<'a>(rows: impl IntoIterator<Item = &'a &'a Post>) -> Vec<u64> {
    rows.into_iter().map(|p| p.id).collect()
}

#[test]
fn groups_keep_first_appearance_order_and_members_keep_stream_order() {
    let posts = seed();
    let groups: Groups<u64, &Post> = posts.group_by(|p| p.author).collect().run().unwrap();

    assert_eq!(groups.len(), 3);
    assert_eq!(groups.keys().copied().collect::<Vec<_>>(), [7, 3, 9]);
    let listed: Vec<(u64, Vec<u64>)> = groups.iter().map(|(k, members)| (*k, ids(members))).collect();
    assert_eq!(listed, [(7, vec![1, 3, 6]), (3, vec![2, 5]), (9, vec![4])]);

    // Stages written before the grouping run before it; the members follow that stream's order.
    let sorted: Groups<u64, &Post> =
        posts.query(|p| p.words >= 50).order_by(|p| (p.words, SortDir::Desc)).group_by(|p| p.author).collect().run().unwrap();
    let listed: Vec<(u64, Vec<u64>)> = (&sorted).into_iter().map(|(k, members)| (*k, ids(members))).collect();
    assert_eq!(listed, [(7, vec![3, 1]), (3, vec![5, 2]), (9, vec![4])]);
}

#[test]
fn a_group_is_navigated_as_a_slice_and_a_missing_key_is_empty() {
    let posts = seed();
    let groups: Groups<u64, &Post> = posts.group_by(|p| p.author).collect().run().unwrap();

    let mine = groups.get(&7);
    assert_eq!(mine.len(), 3);
    assert_eq!(mine[0].id, 1);
    assert_eq!(mine.iter().map(|p| p.words).sum::<i64>(), 1110);
    assert!(mine.first().is_some_and(|p| std::ptr::eq(*p, &posts[0])), "members point into the source");

    let nobody = groups.get(&1000);
    assert!(nobody.is_empty() && !groups.contains_key(&1000) && groups.contains_key(&9));
    assert_eq!(nobody.iter().count(), 0);

    // The members of a group are a source: a group is queried like any collection.
    let long: Vec<&Post> = groups.get(&7).query(|p| p.words > 100).order_by(|p| (p.words, SortDir::Desc)).collect().run().unwrap();
    assert_eq!(long.iter().map(|p| p.id).collect::<Vec<_>>(), [3, 1]);
    assert_eq!(groups.get(&7).query(|p| p.pinned).count().run().unwrap(), 1);
    assert_eq!(groups.get(&1000).query(|_| true).count().run().unwrap(), 0);
}

#[test]
fn the_destination_chooses_the_container() {
    let posts = seed();

    let hashed: HashMap<u64, Vec<&Post>> = posts.group_by(|p| p.author).collect().run().unwrap();
    assert_eq!(ids(&hashed[&3]), [2, 5]);

    let ordered: BTreeMap<u64, Vec<&Post>> = posts.group_by(|p| p.author).collect().run().unwrap();
    assert_eq!(ordered.keys().copied().collect::<Vec<_>>(), [3, 7, 9]);

    let listed: Vec<(bool, Vec<&Post>)> = posts.group_by(|p| p.pinned).collect().run().unwrap();
    assert_eq!(listed.iter().map(|(k, m)| (*k, ids(m))).collect::<Vec<_>>(), [(false, vec![1, 2, 4, 6]), (true, vec![3, 5])]);

    let mut seen = Vec::new();
    for (author, members) in posts.query(|p| !p.pinned).group_by(|p| p.author).all().run().unwrap() {
        seen.push((author, members.len()));
    }
    assert_eq!(seen, [(7, 2), (3, 1), (9, 1)]);

    // An owned source moves its rows into the groups: the buffers are the original ones.
    let rows = vec![Note { id: 1, shelf: 4, text: "first".into() }, Note { id: 2, shelf: 4, text: "second".into() }];
    let buffer = rows[1].text.as_ptr();
    let shelved: Groups<u64, Note> = rows.into_source().group_by(|n| n.shelf).collect().run().unwrap();
    assert!(std::ptr::eq(shelved.get(&4)[1].text.as_ptr(), buffer));
    assert_eq!(shelved.get(&4).iter().map(|n| n.id).collect::<Vec<_>>(), [1, 2]);

    let groups: Groups<u64, Post> = seed().into_source().group_by(|p| p.author).collect().run().unwrap();
    assert_eq!(groups.get(&3).iter().map(|p| p.id).collect::<Vec<_>>(), [2, 5]);
    let moved: Vec<(u64, Vec<Post>)> = groups.into_iter().collect();
    assert_eq!(moved.len(), 3);
}

#[test]
fn keys_need_no_trait_of_their_own() {
    let posts = seed();

    // `Stage` derives nothing but `Queryable`: it is compared as the engine compares it.
    let by_stage: Groups<Stage, &Post> = posts.group_by(q!(|p| p.stage)).collect().run().unwrap();
    assert_eq!(by_stage.len(), 3);
    assert_eq!(ids(by_stage.get(&Stage::Live)), [1, 4, 5]);
    assert_eq!(ids(by_stage.get(&Stage::Draft)), [2, 6]);
    assert!(matches!(by_stage.keys().next(), Some(Stage::Live)));

    // `None` is a key like any other.
    let by_editor: Groups<Option<u64>, &Post> = posts.group_by(|p| p.editor).collect().run().unwrap();
    assert_eq!(by_editor.keys().copied().collect::<Vec<_>>(), [Some(1), None, Some(2)]);
    assert_eq!(ids(by_editor.get(&None)), [2, 4, 6]);

    // A tuple key, and a computed one.
    let by_pair: Groups<(u64, bool), &Post> = posts.group_by(|p| (p.author, p.pinned)).collect().run().unwrap();
    assert_eq!(ids(by_pair.get(&(7, false))), [1, 6]);
    assert_eq!(ids(by_pair.get(&(7, true))), [3]);
    assert!(by_pair.get(&(9, true)).is_empty());
    let by_size: BTreeMap<i64, Vec<&Post>> = posts.group_by(|p| p.words / 500).collect().run().unwrap();
    assert_eq!(by_size.iter().map(|(k, m)| (*k, ids(m))).collect::<Vec<_>>(), [(0, vec![1, 2, 4, 6]), (1, vec![3, 5])]);
}

#[test]
fn a_projection_folds_each_group_into_one_row() {
    let posts = seed();

    let totals: Vec<(u64, u64, i64)> = posts.group_by(|p| p.author).select(|g| (g.key, g.count(), g.sum(|p| p.words))).collect().run().unwrap();
    assert_eq!(totals, [(7, 3, 1110), (3, 2, 760), (9, 1, 50)]);

    // Shapes nest, so a keyed container takes the rest of the row as its value.
    let per_author: BTreeMap<u64, (u64, i64)> =
        posts.group_by(|p| p.author).select(|g| (g.key, (g.count(), g.sum(|p| p.words)))).collect().run().unwrap();
    assert_eq!(per_author, BTreeMap::from([(3, (2, 760)), (7, (3, 1110)), (9, (1, 50))]));
    let counts: HashMap<bool, u64> = posts.group_by(|p| p.pinned).select(|g| (g.key, g.count())).collect().run().unwrap();
    assert_eq!(counts, HashMap::from([(false, 4), (true, 2)]));
    let queue: VecDeque<u64> = posts.group_by(|p| p.author).select(|g| g.count()).collect().run().unwrap();
    assert_eq!(queue, [3, 2, 1]);

    // A filter before the grouping decides which rows are grouped at all.
    let live: Vec<(u64, u64)> =
        posts.query(|p| p.stage == Stage::Live).group_by(|p| p.author).select(|g| (g.key, g.count())).collect().run().unwrap();
    assert_eq!(live, [(7, 1), (9, 1), (3, 1)]);

    let mut widest = 0;
    for (_, longest) in posts.group_by(|p| p.author).select(|g| (g.key, g.max(|p| p.words))).all().run().unwrap() {
        widest = widest.max(longest.unwrap_or(0));
    }
    assert_eq!(widest, 800);
}

#[test]
fn aggregates_skip_nulls_and_an_empty_measure_is_zero_or_none() {
    let posts = seed();

    let scores: Vec<(u64, i64, Option<i64>, Option<i64>)> = posts
        .group_by(|p| p.author)
        .select(|g| (g.key, g.sum(|p| p.score), g.min(|p| p.score), g.max(|p| p.score)))
        .collect().run().unwrap();
    // Author 9 has one post and no score: the sum of nothing is 0, its extremes are `None`.
    assert_eq!(scores, [(7, 3, Some(-2), Some(4)), (3, 9, Some(9), Some(9)), (9, 0, None, None)]);

    // An aggregate takes an expression, in either frontend, and an enum orders by declaration.
    let mixed: Vec<(u64, i64, i64)> =
        posts.group_by(|p| p.author).select(|g| (g.key, g.sum(|p| p.words * 2), g.sum(q!(|p| if p.pinned { p.words } else { 0 })))).collect().run().unwrap();
    assert_eq!(mixed, [(7, 2220, 800), (3, 1520, 640), (9, 100, 0)]);
    let furthest: Vec<(u64, Option<Stage>)> = posts.group_by(|p| p.author).select(|g| (g.key, g.max(q!(|p| p.stage)))).collect().run().unwrap();
    assert!(matches!(furthest[0], (7, Some(Stage::Live))));
    assert!(matches!(furthest[1], (3, Some(Stage::Live))));
    let earliest: Vec<Option<Stage>> = posts.group_by(|p| p.author).select(|g| g.min(q!(|p| p.stage))).collect().run().unwrap();
    assert!(matches!(earliest[..], [Some(Stage::Draft), Some(Stage::Draft), Some(Stage::Live)]));
}

#[test]
fn members_are_kept_only_when_the_projection_asks_for_them() {
    let posts = seed();

    // Summary and members together; the members are still a slice of references.
    let detailed: Vec<(u64, u64, Vec<&Post>)> = posts.group_by(|p| p.author).select(|g| (g.key, g.count(), g.rows())).collect().run().unwrap();
    assert_eq!(detailed.iter().map(|(k, n, m)| (*k, *n, ids(m))).collect::<Vec<_>>(), [
        (7, 3, vec![1, 3, 6]),
        (3, 2, vec![2, 5]),
        (9, 1, vec![4]),
    ]);

    // Members first, aggregates after: the order of the slots does not matter.
    let reversed: Vec<(Vec<&Post>, i64)> = posts.group_by(|p| p.pinned).select(|g| (g.rows(), g.sum(|p| p.words))).collect().run().unwrap();
    assert_eq!(reversed.iter().map(|(m, s)| (ids(m), *s)).collect::<Vec<_>>(), [(vec![1, 2, 4, 6], 480), (vec![3, 5], 1440)]);
}

#[test]
fn both_frontends_group_alike() {
    let posts = seed();
    let floor = 100;

    let by_closure: Vec<(bool, u64, i64)> = posts
        .query(|p| p.words >= floor)
        .group_by(|p| p.pinned)
        .select(|g| (g.key, g.count(), g.sum(|p| p.words)))
        .collect().run().unwrap();
    let by_macro: Vec<(bool, u64, i64)> = posts
        .query(q!(|p| p.words >= floor))
        .group_by(q!(|p| p.pinned))
        .select(|g| (g.key, g.count(), g.sum(q!(|p| p.words))))
        .collect().run().unwrap();
    assert_eq!(by_closure, [(false, 2, 420), (true, 2, 1440)]);
    assert_eq!(by_macro, by_closure);
}

#[test]
fn a_sum_that_overflows_is_an_error() {
    let posts = vec![
        post(1, 1, Stage::Live, false, i64::MAX, None, None),
        post(2, 1, Stage::Live, false, 1, None, None),
    ];
    assert_eq!(posts.group_by(|p| p.author).select(|g| g.sum(|p| p.words)).all().run(), Err(EvalError::ArithmeticOverflow));

    let balanced = vec![
        post(1, 1, Stage::Live, false, i64::MAX, None, None),
        post(2, 1, Stage::Live, false, 1, None, None),
        post(3, 1, Stage::Live, false, -1, None, None),
    ];
    assert_eq!(
        balanced.order_by(|p| p.id).group_by(|p| p.author).select(|g| g.sum(|p| p.words)).all().run(),
        Ok(vec![i64::MAX]),
    );
    assert_eq!(
        balanced.order_by(|p| (p.id, SortDir::Desc)).group_by(|p| p.author).select(|g| g.sum(|p| p.words)).all().run(),
        Ok(vec![i64::MAX]),
    );
}

#[test]
fn whole_query_extremes_avg_and_multi_measure_summarize_across_vec_and_slices() {
    let posts = seed();
    let slice: &[Post] = &posts[..];

    assert_eq!(posts.min(|p| p.words).run(), Ok(Some(10)));
    assert_eq!(slice.max(|p| p.words).run(), Ok(Some(800)));
    assert_eq!(slice.min(|p| p.score).run(), Ok(Some(-2)));
    assert_eq!(slice.max(|p| p.score).run(), Ok(Some(9)));
    assert_eq!(slice.avg(|p| p.score).run(), Ok(Some(3.0)));
    assert!(matches!(slice.min(|p| p.stage).run(), Ok(Some(Stage::Draft))));
    assert!(matches!(slice.max(q!(|p| p.stage)).run(), Ok(Some(Stage::Live))));

    // Empty population and all-null measure population:
    let empty: &[Post] = &[];
    assert_eq!(
        empty.summarize(|g| (g.count(), g.sum(|p| p.words), g.min(|p| p.words), g.max(|p| p.words), g.avg(|p| p.words))).run(),
        Ok((0, 0, None, None, None)),
    );
    assert_eq!(
        slice.query(|p| p.author == 9).summarize(|g| (
            g.count(),
            g.sum(|p| p.score),
            g.min(|p| p.score),
            g.max(|p| p.score),
            g.avg(|p| p.score),
        )).run(),
        Ok((1, 0, None, None, None)),
    );

    let full = slice.summarize(|g| (
        g.count(),
        g.sum(|p| p.words),
        g.min(|p| p.words),
        g.max(|p| p.words),
        g.avg(|p| p.score),
    )).run();
    assert_eq!(full, Ok((6, 1920, Some(10), Some(800), Some(3.0))));
}

#[test]
fn detached_grouped_plan_supports_post_group_having_window_watch_paging_and_composition() {
    let posts = seed();
    let slice: &[Post] = &posts[..];

    let leaderboard = Post::plan()
        .query(|p| p.words >= 10)
        .group_by(|p| (p.author, p.pinned))
        .select(|g| (g.key, g.count(), g.sum(|p| p.words), g.avg(|p| p.words)))
        .query(|r| r.2 >= 60)
        .order_by(|r| ((r.2, SortDir::Desc), r.0.0));

    let from_vec: Vec<((u64, bool), u64, i64, Option<f64>)> = posts.apply(&leaderboard).collect().run().unwrap();
    let from_slice: Vec<((u64, bool), u64, i64, Option<f64>)> = slice.apply(&leaderboard).collect().run().unwrap();
    assert_eq!(
        from_vec,
        vec![
            ((7, true), 1, 800, Some(800.0)),
            ((3, true), 1, 640, Some(640.0)),
            ((7, false), 2, 310, Some(155.0)),
            ((3, false), 1, 120, Some(120.0)),
        ],
    );
    assert_eq!(from_slice, from_vec);
    assert_eq!(slice.apply(&leaderboard).count().run().unwrap(), 4);
    assert!(slice.apply(&leaderboard).skip(3).exists().run().unwrap());
    assert!(!slice.apply(&leaderboard).skip(4).exists().run().unwrap());

    // Watch and paging over a grouped query:
    let mut watched = Vec::new();
    let (_, report) = slice
        .apply(&leaderboard)
        .take(3)
        .all()
        .with_monitor(|m| m.on_item(|row, _| watched.push(row.2)))
        .report()
        .run()
        .expect("grouped watch succeeded");
    assert_eq!(watched, vec![800, 640, 310]);
    assert_eq!(report.progress.yielded, 3);

    let mut pager = slice.apply(&leaderboard).rows();
    let page1 = pager.pull_sync(2).unwrap().unwrap();
    let page2 = pager.pull_sync(2).unwrap().unwrap();
    assert_eq!(page1.len(), 2);
    assert_eq!(page2.len(), 2);
    assert_eq!(pager.total(), None);
    assert_eq!(pager.position(), 4);
    assert!(pager.pull_sync(2).unwrap().is_none());

    // Second-level grouping composed via `.then(..)` across both frontends:
    let by_author_totals = Plan::<((u64, bool), u64, i64, Option<f64>)>::new()
        .group_by(q!(|r| r.0.0))
        .select(|g| (g.key, g.sum(|r| r.2)))
        .order_by(|r| r.0);
    let rolled_up = leaderboard.then(&by_author_totals);
    let per_author: Vec<(u64, i64)> = slice.apply(&rolled_up).collect().run().unwrap();
    assert_eq!(per_author, vec![(3, 760), (7, 1110)]);
    assert!(!rolled_up.describe().is_empty());
}

#[test]
fn means_preserve_integer_cancellation_and_finite_real_results() {
    let rows = vec![1_i64 << 54, 1, -(1_i64 << 54)];
    let third = Some(1.0 / 3.0);
    assert_eq!(rows.avg(|v| *v).run(), Ok(third));
    assert_eq!(rows.avg(q!(|v| *v + 0)).run(), Ok(third));
    assert_eq!(rows.summarize(|g| (g.avg(|v| *v), g.avg(|v| *v + 0))).run(), Ok((third, third)));
    assert_eq!(rows.group_by(|v| *v > i64::MIN).select(|g| g.avg(|v| *v)).all().run(), Ok(vec![third]));
    let extremes = vec![f64::MAX, f64::MAX, -f64::MAX];
    let result = extremes.avg(|v| *v).run().unwrap().unwrap();
    assert!((result / (f64::MAX / 3.0) - 1.0).abs() < 2.0 * f64::EPSILON);
}

#[test]
fn portable_trim_alphabet_matches_rust() {
    let whitespace: String = (char::MIN..=char::MAX).filter(|c| c.is_whitespace()).collect();
    assert_eq!(linqr::ir::TRIM_WHITESPACE, whitespace);
}
