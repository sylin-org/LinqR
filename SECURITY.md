# Security policy

## Reporting a vulnerability

Report suspected vulnerabilities privately by email to security@sylin.org or via [GitHub Private Vulnerability Reporting](https://github.com/sylin-org/LinqR/security/advisories/new). Do not open a public issue, pull request, or discussion.

Include what you can of:

- the crate and version (plus database engine and version if an adapter is involved);
- the smallest query, plan, or wire/codec request that reproduces the issue;
- what you expected and what happened;
- whether the issue is already public.

Maintainers aim to acknowledge private reports within 5 business days and coordinate disclosure and fixes through GitHub Security Advisories (GHSA) and the RustSec advisory database.

## Trust boundaries and what counts

LinqR distinguishes three trust boundaries:

1. Trusted Rust callers constructing typed `Rule`, `Plan`, and `Question` values in-process.
2. Untrusted external callers submitting JSON (`linqr-wire`) or text (`linqr-codec`) queries against an application-supplied `Permit` and `WireLimits`.
3. External storage engines and drivers executing compiled, parameterized requests.

The following guarantees are security boundaries; bypassing any of them is a vulnerability:

- Mandatory row scopes: a `.scoped(..)` or `.under(..)` restriction applies ahead of every caller stage. Every query, cursor and saved plan must enforce it before caller expressions and windows. An external client must never receive hidden rows or be responsible for enforcing the restriction.
- Column grants and veiling: a `Guard` or `Permit` controls which columns a query can filter, sort, project, cursor-seek, or explain. Reading a refused column, disclosing a denied column's type on refusal, or presenting a veiled column in the clear (including through `distinct`, `group_by`, or aggregates) breaks this guarantee. Authorized typed Rust results retain their original values. Use the wire encoder or the grant’s presenter before showing them to a caller.
- Parameterized execution: query values reach storage engines as bound parameters, never interpolated into SQL or command text.
- Untrusted wire and codec bounds: `linqr-wire` JSON payloads and `linqr-codec` text queries must stay within their `Permit`, `WireLimits` (`default_take`, `max_take`), filter nesting depth (`MAX_FILTER_DEPTH = 64`; 63 from JSON text), and total `in`-list value cap (`MAX_IN_VALUES = 1,024`) regardless of input shape.
- Memory safety: no query, row, or request causes memory unsafety. The workspace forbids unsafe code (`unsafe_code = "forbid"`) across `linqr`, `linqr-store`, `linqr-wire`, `linqr-codec`, `linqr-stream`, `linqr-parquet`, `linqr-redb`, and `linqr-qdrant`. Adapters that wrap C libraries or external drivers (`linqr-sqlite` via bundled SQLite, `linqr-sqlx`, `linqr-mongodb`, `linqr-fs`) inherit upstream driver security advisories.

### Qdrant scope enforcement

Externally exposed endpoints must use the default remote-only policy. The
adapter refuses a mandatory predicate it cannot enforce exactly on every
input before sending any request. Approximate ranking grants no additional
access.

Only internal applications already authorized to receive all candidate rows
may call `allow_host_scope_filtering()`. The trusted application then forms
part of the enforcement boundary. It may fetch hidden candidates, but the
scope still runs before caller expressions, ranking and windows. The host
chooses this policy when constructing handles. Never let a request select
it. A native join requires the same client and scope policy on all inputs.

### Host responsibilities (out of scope for LinqR)

- Enforcing HTTP/RPC request body size limits, authentication, rate limiting, and query execution timeouts (for example, `tokio::time::timeout` or PostgreSQL `statement_timeout`). `WireLimits` bounds row counts and query shape, not wall-clock CPU or database I/O time.
- Sanitizing internal `StorageError` or engine errors before returning them to untrusted external clients (`WireError` escapes control characters and truncates long snippets, and `WireError::AccessDenied` omits column types).
- Restricting `linqr-fs` to directories writable only by trusted processes when symlink containment matters (see [`linqr-fs`](adapters/linqr-fs/README.md)).
- Avoiding untrusted input in the optional `verify` SAT/interval solver on latency-sensitive request paths.

Wrong results that do not cross these boundaries are ordinary bugs; open an [issue](https://github.com/sylin-org/LinqR/issues).

## Supported versions

Fixes ship as new releases on crates.io. During [LinqR:Prelude](VISION.md#prelude) (all releases before `1.0.0`), only the latest release receives security fixes.
