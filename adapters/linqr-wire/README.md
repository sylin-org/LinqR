# linqr-wire

JSON query boundary for [`linqr`](https://crates.io/crates/linqr): deserialize client or tool requests, enforce row scopes, column permits, and row limits, and return presented JSON results.

```sh
cargo add linqr linqr-wire
```

Minimum supported Rust version: `1.89` (no async runtime required; supports both sync and async sources).

## Executing a guarded JSON query

The code below uses the `serde_json::json!` macro. Add its crate to the example project.

```sh
cargo add serde_json
```

In this example, a client requests open tickets sorted by points descending, while the application restricts execution to tenant 42 (hiding ticket 43):

```rust
use linqr::guard::Permit;
use linqr::prelude::*;
use linqr_wire::{Questions, WireLimits, WireResponse};
use serde_json::json;

#[derive(Queryable)]
struct Ticket {
    id: u64,
    tenant_id: u64,
    open: bool,
    points: i64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tickets = vec![
        Ticket { id: 41, tenant_id: 42, open: true, points: 3 },
        Ticket { id: 42, tenant_id: 42, open: true, points: 8 },
        Ticket { id: 43, tenant_id: 7, open: true, points: 13 },
    ];

    // A request as a client or an agent sends it.
    let request = json!({
        "filter": { "field": "open", "op": "eq", "value": true },
        "order_by": [{ "field": "points", "dir": "desc" }],
        "select": ["id", "points"]
    });

    // The caller sees tenant 42 only, whatever the request asks for.
    let permit = Permit::from(Ticket::rule(|t| t.tenant_id == 42));
    let limits = WireLimits { default_take: 10, max_take: 50 };
    let question = permit.answers(limits).json(request)?;
    let WireResponse::Rows(rows) = tickets.ask(&question)? else { unreachable!() };

    assert_eq!(rows, [json!({ "id": 42, "points": 8 }), json!({ "id": 41, "points": 3 })]);
    Ok(())
}
```

Even an unfiltered request stays restricted to tenant 42.

## Column grants and veiling

`Permit::from(rule)` restricts rows while leaving columns readable. To refuse private columns or veil sensitive values before they reach JSON or schema discovery, pair the row filter with a `GuardContributor` in `Permit::new`:

```rust
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit, Veil};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr_wire::{AllOrError, Questions, WireError, WireLimits, WireQuery, WireResponse};
use serde_json::json;

#[derive(Queryable)]
struct Ticket {
    id: u64,
    tenant_id: u64,
    secret_token: String,
    customer_email: String,
}

struct SupportGuard;

impl GuardContributor<()> for SupportGuard {
    fn check_column(&self, col: &ColumnDef, _usage: ColumnUsage, _: &()) -> AccessDecision {
        if col.path == ["secret_token"] {
            AccessDecision::Deny("secret_token is private".into())
        } else {
            AccessDecision::Abstain
        }
    }

    fn veil(&self, col: &ColumnDef, _: &()) -> Option<Veil<()>> {
        if col.path != ["customer_email"] {
            return None;
        }
        Some(|value, _| match value {
            Scalar::Str(s) => format!("***@{}", s.split('@').nth(1).unwrap_or("***")),
            _ => "***".into(),
        })
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let permit = Permit::new(
        Ticket::rule(|t| t.tenant_id == 42),
        Guard::allow_unclassified().with(SupportGuard),
        (),
    );

    // Denied columns disappear from generated JSON Schemas and MCP descriptors.
    let schema = permit.schema();
    assert!(schema["properties"].get("secret_token").is_none());

    let tickets = vec![Ticket {
        id: 1,
        tenant_id: 42,
        secret_token: "tok_live".into(),
        customer_email: "alice@example.com".into(),
    }];
    let limits = WireLimits::default();

    // Touching a denied column fails with AccessDenied before reading operands.
    let bad = WireQuery::try_from(json!({
        "filter": { "field": "secret_token", "op": "eq", "value": "tok_live" }
    }))?;
    assert!(matches!(
        permit.answers(limits).compile(&bad),
        Err(WireError::AccessDenied(_))
    ));

    // Veiled columns are masked in JSON output.
    let ok = WireQuery::try_from(json!({ "select": ["id", "customer_email"] }))?;
    let question = permit.answers(limits).compile(&ok)?;
    let WireResponse::Rows(rows) = tickets.ask(&question)? else { unreachable!() };
    assert_eq!(rows, [json!({ "id": 1, "customer_email": "***@example.com" })]);

    let selection = permit.answers(AllOrError { max_rows: 10 }).compile(&ok)?;
    let baseline = tickets.ask(&selection)?;
    let inserted = selection.change(None, Some(&tickets[0]))?;
    assert_eq!(inserted, Some(Delta::Entered(baseline[0].clone())));
    Ok(())
}
```

The capacity probe returns an immutable `KeyedAnswer` only after a successful
complete read. Use `answer.snapshot(source, epoch, Some(revision))` to carry
the compiled selection into a keyed view. Obtain the revision from the same
consistent read. The host identifies the logical source and updates the epoch
on every grant change, including source-side restrictions. Use
`let identity = selection.identity(source, epoch);` for the same log.

For one listener, `selection.change(before, after)?` compares the authorized
key and presented values. An edit hidden by the projection or a veil is
silent. With `linqr-stream`, pass that result directly to
`view.advance(&identity, revision, change)?` for a single-edit revision.

For many listeners enable `router`, register each selection with
`selection.subscribe(&mut router)?` and iterate
`router.route_pair(before, after)?`. Each `(id, was, now)` gives the matching
sides to pass to the corresponding `selection.change(was, now)?`. Collect
changes per listener and advance every view once per revision. See the
[queue example](https://github.com/sylin-org/LinqR/blob/main/examples/review_queue/examples/follow.rs)
for baseline, direct edits and recovery.

## Wire JSON reference

`WireQuery` accepts the following top-level JSON fields (`deny_unknown_fields`):

| Field | Shape | Purpose |
| --- | --- | --- |
| `filter` | Predicate object or `{"and": [...]}` / `{"or": [...]}` / `{"not": {...}}` | Filter expression (`{"field", "op", "value"}`, omitting `value` for `is_null` / `is_not_null`) |
| `order_by` | `[{"field": "...", "dir": "asc" \| "desc"}]` | Sort keys (each field at most once) |
| `select` | `["field1", "nested.field2"]` | Projected columns (each field at most once) |
| `distinct` | `bool` | Deduplicate projected rows |
| `skip` / `take` | `usize` | Window offset and row limit (capped by `WireLimits::max_take`) |
| `page` | `true` | Request the first ordered page with a positive limit |
| `cursor` | `string` | Continue a page with its opaque token |
| `terminal` | `"count"` \| `"exists"` | Whole-query scalar terminal |
| `aggregate` | `{"alias": {"op": "count"\|"sum"\|"avg"\|"min"\|"max", "field": "..."}}` | One summary over matching rows, or one per group |
| `group_by` | `["key"]` | Return each distinct key with its requested measures. Order and window the groups. |

Supported filter `op` values: `eq`, `ne`, `lt`, `le`, `gt`, `ge`, `in`, `contains`, `starts_with`, `ends_with`, `icontains`, `istarts_with`, `iends_with`, `ieq`, `is_null`, `is_not_null`.

## Pick the answer the caller needs

Import `linqr_wire::{AllOrError, Questions}`. Use `.json(input)?` for JSON text (`&str`) or a `serde_json::Value` or `.compile(&request)?` for a decoded `WireQuery`. Both paths check the same field uses, shape and budget.

| Intent | Call | Result |
| --- | --- | --- |
| Match a trusted predicate | `request.compile::<Ticket>()?` | A typed rule. Any non-filter operation fails. |
| Match under a grant | `permit.compile(&request)?.matches(&ticket)?` | A Boolean after the mandatory scope and requested predicate. |
| Answer a request | `permit.answers(limits).compile(&request)?` | Ask with `tickets.ask(&question)?` or `table.ask(&question).await?`. |
| Choose output paths | `tickets.under(&permit).select_fields(&names)?.all()?` | Import `SelectFields` for checked paths and masked JSON. |
| Track complete membership | `permit.answers(AllOrError { max_rows }).compile(&request)?` | Ask for every matching key and visible row. Overflow fails the entire read. |

An answer carries `kind` and `data`. The kind is `rows`, `page`, `count`, `exists`, `summary` or `groups`. A page contains `items`, `next_cursor` and `has_more`. For nested row objects, call `.nested()` on the compiled question. [`linqr-codec`](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-codec/README.md) can write the same answer to multiple sinks.

By default, a keyed request accepts only a filter and a selection containing every unmasked identity field. Use `let watch = permit.answers(AllOrError { max_rows });` for both `watch.describe_tool("watch")` and `watch.compile(&request)?`. When the source imposes additional restrictions, bind them once with `let selection = selection.under(&source_permit)?;` before taking a baseline or processing edits.

Use `rows.ask(&selection)?` for the baseline and `selection.change(before, after)?` for edits. Pass `Some(&row)` for each available version and `None` for a missing side. A change to a hidden field stays silent.

For multiple listeners, enable `linqr-wire/router`. Then `let id = selection.subscribe(&mut router)?;` registers interest. Use `selection.present(&row)?` on an insert even after a routing hit. It checks the actual row and returns `None` for a miss.

### Choosing join keys and snapshot order

`matching_keys` checks filter and projection access on each requested key
and rejects veiled keys before reading rows. It keeps the scope and predicate.
Use `matching_rows` for whole typed entities when every column is visible
and filterable. Both fail on overflow. With the `router` feature, a compiled
predicate can also register interest through `rule.subscribe(&mut router)?`.

```rust
use linqr::prelude::*;
use linqr::guard::{Guard, Permit};
use linqr_wire::{AllOrError, Questions, WireQuery};
use serde_json::json;

#[derive(Queryable, Clone)]
struct Sensor { code: i64, value: i64 }

let rows = vec![Sensor { code: 1, value: 5 }, Sensor { code: 2, value: 8 }];
let permit = Permit::new(Sensor::rule(|s| s.value > 0), Guard::allow_unclassified(), ());
let rule = permit.compile(&WireQuery::default())?;
assert_eq!(rule.matching_keys(&rows, &["code"], 2)?[0], [Scalar::I64(1)]);
assert_eq!(rule.matching_rows(&rows, &["code"], 2)?.len(), 2);

let watch = permit.answers(AllOrError { max_rows: 2 })
    .with_key_columns(&["code"]).allow_ordering();
let question = watch.json(json!({
    "select": ["value"], "order_by": [{"field": "value", "dir": "desc"}]
}))?;
let snapshot = rows.ask(&question)?;
assert_eq!(snapshot[0], (vec![Scalar::I64(2)], json!({"value": 8})));
# Ok::<(), Box<dyn std::error::Error>>(())
```

Host keys must be projectable and unveiled, even when omitted from the
display. Use `with_key_columns(&[])` only for a singleton. A keyed view
rejects duplicate identities. Ordering affects complete reads, while edits
still compare individual keys and presented values.

## Combining partial answers

The host must check its expected shard list against authenticated replies,
reject duplicates and missing shards, and verify the current grant and
selection before extracting rows. See the [review queue host](../../examples/review_queue/src/federation.rs)
for a complete typed example.

Use `answers.compile(&query)?.merge(parts)?` after each source has applied
its own mandatory scope, permits and filter. The prepared answer uses the
global default and maximum take, the declared enum order, numeric decimal
comparisons and typed sum identities and bounds. Merged duration sums are
signed microseconds. Each shard must contribute exactly once. Request complete partial answers without
a local skip or truncation. Apply the original global query only at the merge. A
truncated answer cannot tell the merger which rows or groups were lost.

```rust
use linqr_wire::{WireQuery, WireResponse, federated::merge_responses};
use serde_json::json;

let query = WireQuery::try_from(json!({"order_by":[{"field":"score","dir":"desc"}],"take":1}))?;
let parts = vec![
    WireResponse::Rows(vec![json!({"score":2})]),
    WireResponse::Rows(vec![json!({"score":5})]),
];
assert_eq!(merge_responses(&query, parts)?, WireResponse::Rows(vec![json!({"score":5})]));
# Ok::<(), linqr_wire::WireError>(())
```

The standalone `merge_responses` example above uses only JSON and the explicit
window. It has no schema or default limit. An empty sum returns null there.

Supply each authorized sort key in every row. Use `federated::strip_fields`
after merging to remove keys added for sorting. Ties keep source order and
then row position. Ascending scalar order is null, boolean, number, text.
Text compares lexically. Use only fields whose wire order matches the intended
order. Variant declaration order and typed comparisons of formatted strings
cannot be inferred from JSON.

Counts use checked addition and existence uses OR. Grouped answers combine
equal key tuples before ordering and applying the global window. Summaries and
groups support count, sum, min and max. Sum accepts consistent integral,
floating-point or decimal-string partials. Floating-point addition follows
response order and can differ from a single pass due to rounding. For a mean,
request separate sum and non-null count partials. The merger rejects bare
averages, pages, distinct answers and per-group windows.

## Validation, limits, and encoding

The compiling permit checks a field before its operand is parsed. Use the caller's actual grant here. A narrower source checks the original field uses again before reading, even when the predicate simplifies away. An omitted selection shrinks to visible fields. An explicit selection must remain available in full.

Every request runs under `WireLimits`. Each field may appear at most once in `order_by`, filters nest up to 64 levels (63 levels when parsed from JSON text because of the JSON reader's own nesting limit), and `in` lists hold at most 1,024 values in total. Error messages escape control characters and truncate long snippets; enforce request body size limits and execution timeouts at your HTTP or RPC layer.

Output values round-trip as valid request literals: byte strings use hex (with or without `0x`) or `base64:`-prefixed base64; dates use `YYYY-MM-DD` (signed outside 0000 to 9999, such as `-0044-03-15` or `+10000-01-01`); unit enums use their canonical `QueryableEnum::VARIANTS` names (customizable via `#[linqr(rename_all = "...")]` / `#[linqr(rename = "...")]`). For floating-point parameters, integer literals must be exactly representable at the field's width (for `f32`, `16777216` is accepted while `16777217`, `16777217.0`, and `1.6777217e7` are rejected), fractional values round at the target width, and nonzero values that underflow to zero are rejected. Veiled columns are masked in row projections and rejected in `distinct`, `group_by`, and `aggregate` so raw values cannot leak through grouping or reductions.

`permit.schema()` reports the general column grant. Use `permit.describe_tool("match")` for a predicate, `permit.answers(limits).describe_tool("search")` for bounded answers and `permit.answers(AllOrError { max_rows }).describe_tool("watch")` for complete membership. Each tool offers only the uses available to that kind of question. A watch with an unavailable key offers no fields.

## Documentation

[API docs](https://docs.rs/linqr-wire) · [Binding a wire query](https://github.com/sylin-org/LinqR/blob/main/docs/ADAPTERS.md#binding-a-wire-query) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
