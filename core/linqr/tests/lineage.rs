use linqr::ir::{ColumnOrigin, FieldId};
use linqr::prelude::*;

#[derive(Queryable)]
struct Details {
    #[linqr(note("sample", "label", "nested"))]
    summary: String,
}

#[derive(Queryable)]
struct Entry {
    id: i64,
    #[linqr(note("sample", "label", "title"))]
    title: String,
    draft: Option<Details>,
    #[linqr(note("sample", "label", "items"))]
    tags: Vec<String>,
}

#[derive(Projection)]
struct Card {
    preview: Option<String>,
    heading: String,
    score: i64,
}

#[cfg(feature = "guard")]
fn check_nested_note(plan: &linqr::ir::LogicalPlan<Entry>) {
    use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor};

    struct Check;
    impl GuardContributor<()> for Check {
        fn check_column(
            &self,
            col: &linqr::ir::ColumnDef,
            _: ColumnUsage,
            _: &(),
        ) -> AccessDecision {
            match col.note("sample", "label") {
                Some("nested") => AccessDecision::Deny("nested summary".into()),
                _ => AccessDecision::Permit,
            }
        }
    }
    let permit = Permit::new(
        Entry::rule(|e| e.id > 0),
        Guard::allow_unclassified().with(Check),
        (),
    );
    assert!(permit.check(plan).is_err());
    assert!(permit.check(&Entry::plan().select(|e| e.title)).is_ok());
}

#[test]
fn projection_uses_bound_leaves_in_both_frontends() {
    let schema = Entry::schema();
    let tags = schema.col(FieldId(3));
    assert_eq!(
        tags.array_element().unwrap().note("sample", "label"),
        Some("items")
    );
    let plain = Entry::plan().select(|e| Card(e.draft.summary, e.title, e.id + 1));
    let explicit = Entry::plan().select(q!(|e| Card {
        preview: e.draft.summary,
        heading: e.title,
        score: e.id + 1
    }));
    for plan in [plain, explicit] {
        #[cfg(feature = "guard")]
        check_nested_note(&plan);
        let mut origins = plan.projection_origins();
        for (index, label) in [(2, "nested"), (1, "title")] {
            let Some(ColumnOrigin::Direct {
                schema: source,
                field,
            }) = origins.next()
            else {
                panic!("expected forwarded leaf")
            };
            assert_eq!((source, field), (schema, FieldId(index)));
            assert_eq!(source.col(field).note("sample", "label"), Some(label));
        }
        assert_eq!(origins.next(), Some(ColumnOrigin::Derived));
        assert_eq!(origins.next(), None);
        let mut sources = Vec::new();
        assert!(plan.visit_projection_sources(2, |s, f| sources.push((s, f))));
        assert_eq!(sources, [(schema, FieldId(0))]);
        assert!(!plan.visit_projection_sources(3, |_, _| unreachable!()));
    }
}

#[test]
fn joined_fields_retain_their_individual_schemas() {
    let entries = Vec::<Entry>::new();
    let details = Vec::<Details>::new();
    let plan = entries
        .join(details.on(|a, b| a.title == b.summary))
        .select(|a, b| (b.summary, a.title))
        .plan();
    assert!(plan.projection_origins().eq([
        ColumnOrigin::Direct {
            schema: Details::schema(),
            field: FieldId(0)
        },
        ColumnOrigin::Direct {
            schema: Entry::schema(),
            field: FieldId(1)
        },
    ]));
    let mut inputs = Vec::new();
    assert!(plan.visit_projection_sources(0, |s, f| inputs.push((s, f))));
    assert_eq!(inputs, [(Details::schema(), FieldId(0))]);
}
