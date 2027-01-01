//! A consumer can rank a narrow projection and revalidate a winner on delivery.
use linqr::entity::ColumnDef;
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Permit};
use linqr::ir::{ExprNode, FieldId, FieldValue, Scalar, ScalarRow};
use linqr::prelude::*;
use linqr_sqlite::Sqlite;
use std::borrow::Cow;

#[derive(Queryable, Debug)]
struct Ticket {
    id: i64,
    title: String,
    detail: String,
}

#[derive(Projection, Debug, PartialEq)]
struct Candidate {
    id: i64,
    title: String,
}

#[tokio::test]
async fn rank_narrowly_then_recheck_the_same_projection_on_the_delivered_row() -> anyhow::Result<()>
{
    for input in [
        Ticket::plan().select(|t| Candidate(t.id, t.title)),
        Ticket::plan().select(q!(|t| Candidate {
            id: t.id,
            title: t.title
        })),
    ] {
        input.prepare()?;
        assert_eq!(input.needed_fields(false), [Ticket::F_ID, Ticket::F_TITLE]);
        let score_inputs = input.all();
        let recheck = input.first();
        let permit = Permit::from(Ticket::rule(|t| t.id > 0));
        let checked = score_inputs.under(&permit)?;
        let db = Sqlite::in_memory()?;
        let table = db.create_table_named::<Ticket>("tickets")?;
        let selection = (&table).order_by(|t| t.id).take(2);
        let pending = selection.clone().ask(&checked);

        // An unpolled terminal sees the later insert. Reading detail on the loser fails.
        db.driver().execute_batch(
            "INSERT INTO tickets (id, title, detail) VALUES
             (0, 'hidden', ''), (1, 'winner', 'ok'), (2, 'other', CAST(x'ff' AS TEXT))",
        )?;
        let inputs = pending.await?;
        assert_eq!(inputs.iter().map(|c| c.id).collect::<Vec<_>>(), [1, 2]);
        assert!(
            selection
                .clone()
                .ask(&Ticket::plan().all().under(&permit)?)
                .await
                .is_err()
        );
        let winner = &inputs[0];
        let deliver = Ticket::rule(|t| t.id == winner.id).all();
        let delivery = deliver.under(&permit)?;
        let rows = selection.clone().ask(&delivery).await?;
        assert_eq!(rows.len(), 1);
        let current = |row: &Ticket| std::slice::from_ref(row).ask(&recheck);
        assert_eq!(current(&rows[0])?.as_ref(), Some(winner));

        db.driver()
            .execute_batch("UPDATE tickets SET title = 'edited' WHERE id = 1")?;
        let rows = selection.clone().ask(&delivery).await?;
        assert_eq!(rows.len(), 1);
        assert_ne!(current(&rows[0])?.as_ref(), Some(winner));
        let revoked = Permit::from(Ticket::rule(|t| t.id > 1));
        assert!(
            selection
                .clone()
                .ask(&deliver.under(&revoked)?)
                .await?
                .is_empty()
        );
        db.driver()
            .execute_batch("DELETE FROM tickets WHERE id = 1")?;
        assert!(selection.ask(&delivery).await?.is_empty());
    }
    Ok(())
}

#[test]
fn only_a_direct_local_text_field_can_use_the_borrowed_path() -> anyhow::Result<()> {
    let row = Ticket {
        id: 1,
        title: "café".into(),
        detail: String::new(),
    };
    for text in [
        Ticket::plan().select(|t| t.title),
        Ticket::plan().select(q!(|t| t.title)),
    ] {
        text.prepare()?;
        assert!(text.stages().is_empty());
        let [slot] = text.projections() else {
            panic!("expected one slot")
        };
        let ExprNode::Field(field) = text.arena().node(*slot) else {
            panic!("expected a field")
        };
        assert_eq!(*field, Ticket::F_TITLE);
        let FieldValue::Text(Cow::Borrowed(title)) = FieldValue::read(&row, *field).checked()?
        else {
            panic!("expected borrowed text")
        };
        assert!(std::ptr::eq(title, row.title.as_str()));
        assert_eq!(
            std::slice::from_ref(&row).ask(&text.first())?.as_deref(),
            Some(title)
        );
    }
    for derived in [
        Ticket::plan().select(|t| t.title.starts_with("ca")),
        Ticket::plan().select(q!(|t| t.title.starts_with("ca"))),
    ] {
        derived.prepare()?;
        assert_eq!(derived.needed_fields(false), [Ticket::F_TITLE]);
        assert!(!matches!(
            derived.arena().node(derived.projections()[0]),
            ExprNode::Field(_)
        ));
        assert_eq!(
            std::slice::from_ref(&row).ask(&derived.first())?,
            Some(true)
        );
    }
    Ok(())
}

#[tokio::test]
async fn direct_fields_can_include_all_parts_of_a_generic_key() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Edition {
        #[linqr(key)]
        book: i64,
        title: String,
        #[linqr(key)]
        revision: i64,
        notes: String,
    }

    fn keyed<T: HasKey>(text: FieldId) -> Vec<FieldId> {
        let mut fields = T::KEY_FIELDS.to_vec();
        fields.push(text);
        fields
    }

    let fields = keyed::<Edition>(Edition::F_TITLE);
    let input = Edition::plan().select_fields(&fields)?;
    assert!(!input.needed_fields(false).contains(&Edition::F_NOTES));
    let question = input.all();
    let row = Edition {
        book: 9,
        title: "Rust".into(),
        revision: 2,
        notes: String::new(),
    };
    let rows = std::slice::from_ref(&row);
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Edition>()?;
    db.insert(rows)?;
    let expected = [ScalarRow::new(vec![
        Scalar::I64(9),
        Scalar::I64(2),
        Scalar::Str("Rust".into()),
    ])];
    assert_eq!(rows.ask(&question)?, expected);
    assert_eq!((&table).ask(&question).await?, expected);
    Ok(())
}

struct NoDetail;
impl GuardContributor<()> for NoDetail {
    fn check_column(&self, column: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
        if column.path == ["detail"] {
            AccessDecision::Deny("private".into())
        } else {
            AccessDecision::Abstain
        }
    }
}

#[test]
fn checked_suffix_restricts_before_the_window_and_checks_the_prefix() -> anyhow::Result<()> {
    let rows = [1, 2].map(|id| Ticket {
        id,
        title: String::new(),
        detail: String::new(),
    });
    let page = rows.as_slice().order_by(|t| t.id).take(1);
    let winner = Ticket::rule(|t| t.id == 2).select(|t| t.id).all();
    let all = Permit::from(Ticket::rule(|_| true));
    let second = Permit::from(Ticket::rule(|t| t.id == 2));
    assert!(page.clone().ask(&winner.under(&all)?)?.is_empty());
    assert_eq!(page.ask(&winner.under(&second)?)?, [2]);

    let guard = Guard::allow_unclassified().with(NoDetail);
    let limited = Permit::new(Ticket::rule(|_| true), guard, ());
    let checked = winner.under(&limited)?;
    let prefix = rows.as_slice().order_by(|t| t.detail).take(1);
    assert!(matches!(prefix.ask(&checked), Err(GuardedError::Denied(d)) if d.field == "detail"));
    Ok(())
}
