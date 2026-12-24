//! Exercise inference through the public prelude, including a repeated row type.
use linqr::prelude::*;

#[derive(Queryable)]
struct Node {
    id: i64,
    parent: i64,
    value: i64,
}

fn nodes() -> Vec<Node> {
    vec![
        Node {
            id: 1,
            parent: 0,
            value: 3,
        },
        Node {
            id: 2,
            parent: 1,
            value: 0,
        },
        Node {
            id: 3,
            parent: 1,
            value: 5,
        },
        Node {
            id: 4,
            parent: 3,
            value: 7,
        },
    ]
}

#[test]
fn inline_and_saved_keys_keep_each_occurrence_distinct() -> Result<(), EvalError> {
    let rows = nodes();
    let children = Rel::<Node, Node>::new(q!(|p, c| p.id == c.parent));
    let pairs = rows
        .join(rows.on(|p, c| p.id == c.parent))
        .select(|p, c| (p.id, c.value))
        .all()?;
    assert_eq!(pairs, [(1, 0), (1, 5), (3, 7)]);
    assert_eq!(
        rows.join(children.on(&rows))
            .select(|p, c| (p.id, c.value))
            .all()?,
        pairs
    );
    let outer = rows
        .left_join(children.on(&rows))
        .select(|p, c| (p.id, c.value))
        .all()?;
    assert_eq!(
        outer,
        [
            (1, Some(0)),
            (1, Some(5)),
            (2, None),
            (3, Some(7)),
            (4, None)
        ]
    );
    assert_eq!(
        rows.with(children.on(&rows)).select(|p| p.id).all()?,
        [1, 3]
    );
    assert_eq!(
        rows.with(children.on(&rows).at_least(2))
            .select(|p| p.id)
            .all()?,
        [1]
    );
    Ok(())
}

#[test]
fn a_captured_key_binds_fresh_scopes_on_each_role() -> Result<(), EvalError> {
    fn link(reverse: bool) -> Rel<Node, Node> {
        Rel::<Node, Node>::new(move |p, c| {
            if reverse {
                p.parent == c.id
            } else {
                p.id == c.parent
            }
        })
    }

    let chosen = Node::rule(|p| p.id <= 3);
    let missing = chosen.without(&link(false)).select(|p| p.id);
    let ids = missing.all();
    let roots = chosen.without(&link(true)).select(|p| p.id).all();
    let rows = nodes();
    let parents = rows.scoped(|p| p.id > 1);
    let children = rows.scoped(|c| c.id != 4);
    assert_eq!((&rows, &rows).ask(&ids)?, [2]);
    assert_eq!((&parents, &children).ask(&ids)?, [2, 3]);
    assert_eq!((&children, &parents).ask(&ids)?, [2]);
    assert_eq!((&rows, &rows).ask(&roots)?, [1]);
    assert_eq!((&parents, &children).ask(&missing.count())?, 2);
    assert!(!(&parents, &rows).ask(&chosen.without(&link(true)).exists())?);
    Ok(())
}
