//! Provider fixtures for one-column reads. Each occurrence supplies its
//! own physical input. Neither the entity nor a cached artifact knows the grant.
use anyhow::{Result, bail};
use linqr::Fetch;
use linqr::ir::{EvalError, LogicalPlan, Scalar};
use linqr::join::{
    JoinBackend, JoinExpression, JoinSource, JoinStart, JoinTree, JoinedSource, RelationshipBackend,
};
use linqr::prelude::*;
use linqr_store::sql::{
    CompiledRelational, RelationalDialect, RelationalValue, bind_relational_params,
    compile_relational,
};
use linqr_store::{
    StorageRelation, eval_fused_multi_projected, lower_join_to_physical,
    lower_relation_to_physical, relation_rows,
};
use rusqlite::{Connection, params_from_iter};
use std::borrow::Borrow;

#[derive(Queryable)]
struct Item {
    id: i64,
}

// The fixture uses globally unique IDs, even across tenants.
#[derive(Clone, Debug, PartialEq)]
enum Binding {
    Catalog,
    Shared(Option<Vec<i64>>),
}

use Binding::{Catalog, Shared};

struct Input(StorageRelation<Binding>);

fn input(binding: Binding) -> Input {
    Input(StorageRelation::from_table::<Item>(binding, None))
}

impl LinqSource for Input {
    type Entity = Item;
    type Family = linqr::SyncAdapter;
}

impl JoinSource for Input {
    type Backend = Self;
    fn join_leaf(self, plan: LogicalPlan<Item>) -> Self {
        Self(self.0.with_plan(&plan))
    }
}

impl JoinStart for Input {}

impl Borrow<StorageRelation<Binding>> for Input {
    fn borrow(&self) -> &StorageRelation<Binding> {
        &self.0
    }
}

impl JoinBackend for Input {
    type Family = linqr::SyncAdapter;
    type Source<T: Queryable> = JoinedSource<Self, T>;
    fn into_source<T: Queryable>(tree: JoinTree<Self>) -> Self::Source<T> {
        JoinedSource::new(tree)
    }
}

impl RelationshipBackend<Input> for Input {
    type Filtered = Self;
    fn related(
        left: Self,
        plan: LogicalPlan<Item>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self {
        Self(
            left.0
                .with_plan(&plan)
                .with_semi_join(right.0, on, presence),
        )
    }
}

const DIALECT: RelationalDialect = RelationalDialect::SqliteHeadless;

fn fixture() -> Result<Connection> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE TABLE shared(id INTEGER PRIMARY KEY, tenant INTEGER, archived INTEGER);
         INSERT INTO shared VALUES (1, 8, 0), (2, 7, 1), (3, 7, 0), (4, 7, 0);
         CREATE TABLE catalog(id INTEGER PRIMARY KEY);
         INSERT INTO catalog VALUES (1), (2), (3), (5);",
    )?;
    Ok(db)
}

// Only integer parameters and one integer output are supported by this fixture.
// Compile the logical body once. Build the restricted inputs anew on every read.
fn read(
    db: &Connection,
    compiled: &CompiledRelational,
    params: &[Scalar],
    bindings: &[Binding],
) -> Result<Vec<i64>> {
    let mut args = Vec::new();
    for value in bind_relational_params(&compiled.binds, params, DIALECT)
        .map_err(|e| anyhow::anyhow!("{e:?}"))?
    {
        let RelationalValue::I64(n) = value else {
            bail!("unsupported parameter")
        };
        args.push(n);
    }
    let mut aliases = Vec::new();
    let mut inputs = Vec::new();
    for (index, binding) in bindings.iter().enumerate() {
        let alias = format!("src{index}");
        let sql = match binding {
            Catalog => "SELECT id FROM catalog".to_owned(),
            Shared(None) => bail!("missing tenant grant"),
            Shared(Some(ids)) if ids.is_empty() => "SELECT id FROM shared WHERE 0".to_owned(),
            Shared(Some(ids)) => {
                let slots = ids
                    .iter()
                    .map(|id| {
                        args.push(*id);
                        format!("?{}", args.len())
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                args.push(0);
                format!(
                    "SELECT id FROM shared WHERE tenant IN ({slots}) AND archived = ?{}",
                    args.len()
                )
            }
        };
        inputs.push(format!("{alias} AS MATERIALIZED ({sql})"));
        aliases.push(alias);
    }
    let body = compiled.render_sql_with_tables(DIALECT.placeholder_style(), &aliases)?;
    let sql = format!("WITH {} SELECT * FROM ({body})", inputs.join(", "));
    let mut statement = db.prepare(&sql)?;
    assert_eq!(statement.column_count(), 1);
    let rows = statement.query_map(params_from_iter(args), |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn visible() -> Binding {
    Shared(Some(vec![7]))
}

#[test]
fn rebinding_a_cached_body_restricts_before_the_window() -> Result<()> {
    let db = fixture()?;
    let lower = |binding, floor| {
        let (source, plan) = input(binding)
            .query(|i| i.id > floor)
            .order_by(|i| i.id)
            .take(1)
            .select(|i| i.id)
            .into_parts();
        lower_relation_to_physical(&source.0, &plan, Fetch::All).unwrap()
    };
    let (template, params, slots) = lower(visible(), 0);
    let compiled = compile_relational(&template, DIALECT, false).unwrap();
    assert_eq!(read(&db, &compiled, &params, &slots)?, [3]);
    for (binding, floor, expected) in [
        (Shared(Some(vec![8])), 0, vec![1]),
        (Shared(Some(vec![7, 8])), 1, vec![3]),
        (visible(), 3, vec![4]),
        (Shared(Some(vec![])), 0, vec![]),
        (Catalog, 1, vec![2]),
    ] {
        let (other, values, metadata) = lower(binding, floor);
        assert_eq!(other, template);
        assert_eq!(read(&db, &compiled, &values, &metadata)?, expected);
    }
    assert!(read(&db, &compiled, &params, &[Shared(None)]).is_err());
    assert!(read(&db, &compiled, &params, &[]).is_err());
    Ok(())
}

#[test]
fn join_and_relationship_inputs_are_restricted_independently() -> Result<()> {
    let db = fixture()?;
    let (source, post) = input(visible())
        .join(input(Catalog).on(|a, b| a.id == b.id))
        .select(|a, _| a.id)
        .into_parts();
    let (template, params, slots) = lower_join_to_physical(source.tree(), &post, Fetch::All)?;
    assert_eq!(slots, [visible(), Catalog]);
    let compiled = compile_relational(&template, DIALECT, false).unwrap();
    assert_eq!(read(&db, &compiled, &params, &slots)?, [3]);
    // The same compiled join can read two occurrences of the same table.
    let other = Shared(Some(vec![8]));
    assert!(read(&db, &compiled, &params, &[visible(), other])?.is_empty());
    assert!(read(&db, &compiled, &params, &[visible()]).is_err());

    for (presence, expected) in [(true, vec![3]), (false, vec![1, 2, 5])] {
        let related = if presence {
            input(Catalog).with(input(visible()).on(|a, b| a.id == b.id))
        } else {
            input(Catalog).without(input(visible()).on(|a, b| a.id == b.id))
        };
        let (source, post) = related.order_by(|i| i.id).select(|i| i.id).into_parts();
        let (template, params, slots) = lower_relation_to_physical(&source.0, &post, Fetch::All)?;
        assert_eq!(slots, [Catalog, visible()]);
        let compiled = compile_relational(&template, DIALECT, false).unwrap();
        assert_eq!(read(&db, &compiled, &params, &slots)?, expected);

        // The reference evaluator knows nothing about the provider's bindings.
        let rows =
            |ids: &[i64]| relation_rows(&ids.iter().map(|&id| Item { id }).collect::<Vec<_>>());
        let evaluate = |right: &[i64]| {
            eval_fused_multi_projected(&template, &params, &[rows(&[1, 2, 3, 5]), rows(right)])
        };
        let answer = expected
            .into_iter()
            .map(|id| vec![Scalar::I64(id)])
            .collect::<Vec<_>>();
        assert_eq!(evaluate(&[3, 4])?, answer);
        assert_ne!(evaluate(&[1, 2, 3, 4])?, answer);
    }
    Ok(())
}

#[test]
fn restricting_the_optional_input_preserves_unmatched_left_rows() -> Result<()> {
    let db = fixture()?;
    let (source, post) = input(Catalog)
        .left_join(input(visible()).on(|a, b| a.id == b.id))
        .select(|_, b| b.id.unwrap_or(0))
        .into_parts();
    let (template, params, slots) = lower_join_to_physical(source.tree(), &post, Fetch::All)?;
    let compiled = compile_relational(&template, DIALECT, false).unwrap();
    let mut ids = read(&db, &compiled, &params, &slots)?;
    ids.sort_unstable();
    assert_eq!(ids, [0, 0, 0, 3]);
    Ok(())
}

#[test]
fn a_single_collection_can_be_restricted_before_its_bound_pipeline() -> Result<()> {
    use linqr_mongodb::{MongoSync, compile_cached_mongo};
    use mongodb::bson::doc;

    let Some(raw) = linqr_live::mongo::database() else {
        return Ok(());
    };
    let db = MongoSync::from_db(raw.clone());
    let fixture = linqr_live::mongo::Fixture::new(&db);
    let collection = db.raw_collection(fixture.name());
    collection
        .insert_many([
            doc! { "id": 1_i64, "tenant": 8_i64, "archived": false },
            doc! { "id": 2_i64, "tenant": 7_i64, "archived": true },
            doc! { "id": 3_i64, "tenant": 7_i64, "archived": false },
        ])
        .run()?;
    let (source, plan) = input(visible())
        .order_by(|i| i.id)
        .take(1)
        .select(|i| i.id)
        .into_parts();
    let (template, params, slots) = lower_relation_to_physical(&source.0, &plan, Fetch::All)?;
    let (artifact, _) = compile_cached_mongo(&template).unwrap();
    let (column, _) = artifact.doc_pipeline().columns().next().unwrap();
    let run = |bindings: &[Binding]| -> Result<Vec<i64>> {
        // A root match cannot constrain a nested lookup.
        let [Shared(Some(ids))] = bindings else {
            bail!("expected one restricted input")
        };
        let mut pipeline = artifact.bind(&params)?;
        pipeline.insert(
            0,
            doc! { "$match": { "tenant": { "$in": ids }, "archived": false } },
        );
        collection
            .aggregate(pipeline)
            .run()?
            .map(|row| Ok(row?.get_i64(&column)?))
            .collect()
    };
    assert_eq!(run(&slots)?, [3]);
    assert_eq!(run(&[Shared(Some(vec![8]))])?, [1]);
    assert!(run(&[Shared(Some(vec![]))])?.is_empty());
    assert!(run(&[visible(), Catalog]).is_err());
    Ok(())
}
