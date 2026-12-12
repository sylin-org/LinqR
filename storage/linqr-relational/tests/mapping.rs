use linqr::prelude::*;
use linqr_relational::{column_name, relational, table_name};

#[derive(Queryable)]
enum Role { Admin, Guest }

#[derive(Queryable)]
struct Contact { email: String, phone: Option<String> }

#[relational(table = "people")]
#[derive(Queryable)]
struct Person {
    id: u64,
    #[relational(column = "full_name")]
    name: String,
    #[relational(column = "kind")]
    role: Role,
    contact: Contact,
}

#[relational]
#[derive(Queryable)]
struct Category {
    id: u64,
    #[relational(column = "label")]
    title: String,
}

#[derive(Queryable)]
struct UserAccount { id: u64, active: bool }

#[derive(Queryable)]
struct Box { id: u64 }

fn columns(schema: &linqr::entity::Schema) -> Vec<String> {
    schema.columns.iter().map(column_name).collect()
}

#[test]
fn names_come_from_the_attribute_or_from_the_default_rule() {
    assert_eq!(table_name(Person::schema()), "people");
    assert_eq!(columns(Person::schema()), ["id", "full_name", "kind", "contact_email", "contact_phone"]);

    assert_eq!(table_name(Category::schema()), "categories", "no table given: the default rule");
    assert_eq!(columns(Category::schema()), ["id", "label"]);

    assert_eq!(table_name(UserAccount::schema()), "user_accounts");
    assert_eq!(columns(UserAccount::schema()), ["id", "active"]);
    assert_eq!(table_name(Box::schema()), "boxes");
}

#[test]
fn the_entity_itself_is_unchanged() {
    // The attribute adds notes; the type's name, paths and query surface are what they were.
    let schema = Person::schema();
    assert_eq!(schema.entity, "Person");
    assert_eq!(schema.columns[1].path, ["name"]);
    assert_eq!(schema.note("relational", "table"), Some("people"));
    assert_eq!(schema.note("document", "table"), None, "a note belongs to its owner");
    assert!(UserAccount::schema().notes.is_empty());

    let people = vec![
        Person { id: 1, name: "Ada".into(), role: Role::Admin, contact: Contact { email: "a@x".into(), phone: None } },
        Person { id: 2, name: "Bo".into(), role: Role::Guest, contact: Contact { email: "b@x".into(), phone: None } },
    ];
    let found: Vec<&Person> = people.query(q!(|p| p.role == Role::Guest && p.name == "Bo")).collect_into().unwrap();
    assert_eq!(found.len(), 1);
    let _ = (&found[0].contact.phone, Role::Admin, UserAccount { id: 1, active: true }.active, Box { id: 1 }.id, Category { id: 1, title: String::new() }.title.len());
}

#[test]
fn misuse_does_not_compile() {
    trybuild::TestCases::new().compile_fail("tests/ui/*.rs");
}
