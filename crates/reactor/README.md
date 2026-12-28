# Reactor

A reactive, graph-tracked cache engine for TerminusDB 12. Reactor runs as a
**sidecar in front of one TerminusDB node**, passes the whole HTTP API through
byte-for-byte, caches what it can *prove* it may cache, and learns what to
invalidate by watching commits.

It is a Rust realisation of the [SkipLabs Skip](https://skiplabs.github.io/skip/docs/introduction)
reactive-cache model with TerminusDB as the data source. Full rationale, prior
art and the consistency model: [`docs/reactive-cache-design.md`](../../docs/reactive-cache-design.md).
The implementation contract is [`SPEC.md`](SPEC.md).

## Why this is a good fit

Skip's runtime is a demanded-computation graph of memoized, side-effect-free
derivations over input cells, under MVCC revisions. Everything in that sentence
has a TerminusDB counterpart, and the two expensive ones come for free:

| Skip | TerminusDB / Reactor |
|---|---|
| global transaction id | **commit id** — already a durable total order per branch |
| cell revision `[begin, end)` | a pinned-commit read *is* the snapshot read, natively |
| mutator commit → invalidate → bump | commit lands → fired terms applied → watermark advances |
| `ExternalService.subscribe` | `_ChangeSet` SSE, `/api/changes`, `/api/log` |
| traces (false-positive avoidance) | a content hash per fragment (salsa's backdating) |

## The seven invariants

Everything else follows from these, and each is load-bearing:

1. **Byte-faithful.** Bodies are `Bytes`, never round-tripped through
   `serde_json::Value`. v12 returns numbers at full rational precision and this
   workspace enables `serde_json/arbitrary_precision`; re-serializing would
   reorder keys and could corrupt values. We parse to *inspect*, never to re-emit.
2. **Fills are pinned.** Every fill is issued at `…/local/commit/<id>`, so a
   fragment is exactly "the value at that commit", never a read torn across two.
3. **Commit ids carry no order.** They are content hashes. Ordering is a
   Reactor-local `Position = (Epoch, Seq)`; nothing compares `CommitId`s.
4. **The watermark only advances past a commit we have actually read, and whose
   invalidations we have actually applied.** Capture lag then costs staleness,
   never correctness — which is what makes a shared-disk reader node safe even
   if its filesystem view is strange. The second half is what makes indexing
   work (predicate evaluation) safe to be slow: the watermark *lags*, so a read
   in that window is answered from an older but self-consistent snapshot, and
   never told it is current when it is not.
5. **Soundness over precision.** An analyzer that cannot prove a tight term
   emits a coarser one, or bypasses. Over-invalidation is a performance bug;
   under-invalidation serves wrong bytes.
6. **Unknown routes are forwarded, never cached.** The default never inverts.
7. **Never memoize an error.**

## Status

All five phases of [`SPEC.md`](SPEC.md) are implemented, russian-doll
decomposition of document lists included, and application-computed values on
top. **628 tests pass (542 unit, 86 integration against an embedded TerminusDB
12.1.0-rc3 server)**, plus 16 in [`terminusdb-cache`](../cache). Not
production-ready — see the scope limits below — but soundness, precision *and*
fragment-level reuse are all demonstrated.

| Module | What | State |
|---|---|---|
| `ids`, `term`, `schema_index`, `change` | identity, the invalidation algebra, `fire()` | done |
| `predicate`, `engine/predicates` | filter predicates: the IR, the evaluator verified against the server, and the refcounted `(class, property)` dispatch index | done |
| `engine/*`, `store/*` | the dependency graph, single writer per namespace, content-addressed bodies | done |
| `analyze/*` | request → plan, for document / GraphQL / WOQL | done |
| `compose` | russian-doll decomposition: a list is a spine over per-document fragments | done |
| `capture/*` | `CommitSource` / `ChangeResolver` / `ReadinessGate` / `CommitHistory` + applier | done |
| `frontend/value`, `frontend/scope` | application-computed values: observed dependencies, one snapshot per computation | done |
| `registry` | which namespaces are tracked, and how warm each is | done |
| `frontend/*`, `config`, `main` | the proxy itself | done |
| `tests/*` | fidelity, caching, dependencies, predicates, decomposition, auth, capture, spikes | done |

### What is cached, and what has to be asked for

**`/api/document` is fully cacheable, with no cooperation from the client.** Its
read set is derivable from the request: `id=` is one document, `type=` is a
class's membership, `graph_type=schema` is the schema. GraphQL likewise, because
Reactor injects `_id`/`_type` and maps the response back to documents — and then
**takes them back out of the response**, by excising their byte ranges rather
than re-serializing anything, so a client gets the node's own answer to the
query it actually sent (`strip.rs`, asserted byte-for-byte against the node in
`graphql_does_not_leak_the_fields_reactor_injected`).

**The client's own reads are the POST form, and they are cached.**
`terminusdb-client` reads documents with `POST` + `X-HTTP-Method-Override: GET`,
putting the id in a JSON body, because a lexical or hash key id cannot be
round-tripped through a query string — so the workspace's own client, and
therefore `terminusdb-orm`, never issues `GET /api/document` at all. Reactor
honours the override and lifts the body's fields into the parameter list, so the
whole document analyzer (the whitelist, the projection/framing split, the
`ListSpec`) applies unchanged. Only a `GET` override is honoured, and only
towards more caution: a header can turn a POST into a read, never a GET into a
write. Without this, every typed read was classified as a write and forwarded —
a cache that reported hits on nothing an ORM user ever asked for.

**And a document list is not cached as one blob.** `GET /api/document/<ns>?type=Note`
is cached as a *membership spine* over **one fragment per document**, so a field
change to one member costs one child refill rather than the whole list — see
[Russian-doll decomposition](#russian-doll-decomposition) below.

**Counts and id lists depend on membership, not on field values.** This is the
other half of the same idea, and it matters because applications (and
`terminusdb-orm`) read in two steps: first ask *which* documents, then batch-load
*what is in them*. The two questions have different dependencies and Reactor
keeps them apart:

| Read | Depends on |
|---|---|
| `_count(Person: {})`, `?type=Person&counted=true` | `Members(Person)` — a create or a delete, nothing else |
| `?ids=Person/a,Person/b` | those two documents existing, and each one's contents by itself |
| `_count(Person: {name: {eq: "Ann"}})`, `{age: {ge: "30"}}`, `_and`/`_or`/`_not` over the same | `Predicate(…)` — a document entering or leaving *that set*, decided per commit |
| `{ Person { _id tickets { _id } } }` | membership, plus the traversed properties and their targets' membership |
| `{ Person { _id name } }` | the above **and** every returned document's contents |

So a total count survives every field edit — the case it most needs to survive,
since paging metadata is re-read on every write — while an id-only GraphQL
selection survives field edits to the very documents it lists, and still dies
when an edge is re-pointed, a member appears, or a target is deleted. Put one
scalar field anywhere in the selection and it goes back to depending on field
values, because then a field value is in the response. Reactor requires a
*proof* of id-only-ness: an unknown field, a backlink or a `_path_to_` is enough
to fall back, because under-invalidating an id list serves stale ids.

**A filter is indexed as a predicate, not as a value.** A range, a conjunction, a
negation selects a set no term can name; as `Class(C)` it would be fired by *any*
field change to *any* instance. A single `eq` does name a bucket, `Index{C,p,v}`,
but any document made or deleted in the class dirties that, and a lookup by key
is the read there is most of. `Index` is kept for an `eq` on a datatype whose
comparison was not measured.

Reactor instead indexes the **predicate**. Capture already hands the writer the
whole before and after document for every change, so membership can be decided
rather than guessed:

```text
entered   = !member(before) &&  member(after)
left      =  member(before) && !member(after)
unchanged =  member(before) == member(after)   // fires nothing
```

with `member(doc) = doc exists && pred(doc)` — which is why a create and a
delete need no special case. Each live predicate is registered under the
`(class, property)` pairs it mentions, so a commit only evaluates predicates
mentioning a property that actually moved, and conjunctions and negations are
exact because we hold every field and not just the one that changed.

Three things bound it:

* **Agreement with the server is the gate.** An evaluator that disagrees about
  collation, numeric coercion or a missing field under `ne` produces *silent*
  staleness. So only operators and declared ranges verified against a live node
  are indexed — `eq`/`ne`/`lt`/`le`/`gt`/`ge` plus `_and`/`_or`/`_not`, on
  `xsd:string`, `xsd:boolean`, `xsd:double`, `xsd:int` and `xsd:integer` — and
  `tests/predicates.rs` re-checks every one of them against the server's own
  filtered answer. `regex`, `startsWith`, the collection operators, nested
  filters across links and several ranges the server mishandles are
  **unindexable by construction** and keep `Class(C)`.
* **Backpressure degrades precision, not latency.** Over
  `[predicates].max_evaluations_per_commit` the commit invalidates every
  predicate on the classes it touched instead — as coarse as before, bounded,
  and counted as `reactor_predicate_evaluations_skipped`.
* **The watermark waits for it.** Evaluation runs on a worker pool, but the
  writer publishes the watermark only after the invalidations are applied, so
  slow indexing makes the watermark *lag* rather than advance past work it has
  not done. See "Consistency" below.

**WOQL is opt-in.** A WOQL query can return data without revealing which
entities the data was derived from:

```text
select ?n where { alice friend ?f . ?f name ?n }
```

The answer is a list of names. Nothing in it identifies `?f`, so renaming one of
those friends changes the answer with no trace in the cached bytes — and the AST
is no help either, because the subject is a variable. Our analyzer is *sound*
about this (the regression test
`a_traversal_through_unnamed_documents_depends_on_everything` proves it emits the
`Everything` barrier), but soundness is not the issue: an entry that depends on
`Everything` is filled, stored and then discarded by the very next commit in the
namespace. Overhead and an extra thing to get wrong, for no hit rate.

So a WOQL read is cached **only** when the caller states what invalidates it:

```http
POST /api/woql/admin/mydb
X-Reactor-Invalidate-On: class:Person, members:Company
```

From Rust, additively and without hand-writing the header:

```rust
use terminusdb_client::CacheCondition;

let result = client
    .query_with_conditions(Some(spec), query, &[CacheCondition::class("Person")])
    .await?;
```

Three rules, all of them deliberate:

* **No conditions ⇒ forwarded uncached.** The safe default, not a failure.
* **An unparseable condition ⇒ forwarded uncached**, and said so in
  `Cache-Status`. A condition we misunderstood is worse than none, because we
  would cache against a term that never fires.
* **A condition cannot widen what is allowed.** The AST analysis still refuses a
  query carrying a write (that becomes a forwarded write) or one reading another
  database via `Using`/`From`/`Into`. A client may say *when* an answer dies; it
  may not thereby make a mutation or a cross-namespace read cacheable.

A commit-pinned WOQL query (`…/local/commit/<id>`) is cached with no condition,
because nothing can change under it.

Stating a *wrong* condition is the one way to get stale data out of Reactor, and
it is the caller's to get right: name every class the query touches.

The condition grammar (`Term`'s `Display`/`parse`, round-tripped in both crates):

```text
doc:Person/alice          docfield:Person/alice.name   edge:Person/alice.friend
members:Person            class:Person                 classfield:Person.name
index:Person.name="Ann"   backlink:Person/alice.friend<-Person
path:Person,Company       schema                       everything
```

`index:` values are canonical JSON, so `=30` is the number and `="30"` is the
string — a bare `=Ann` is rejected rather than guessed at, because guessing the
type wrong produces a condition that silently never fires.

### Values the application computes

`/_reactor/value/{org}/{db}/{branch}?key=…` is the one entry point that puts
something into the graph Reactor did not derive. An application hands over bytes
with two facts attached — **the commit they were computed at** and **what their
inputs depended on** — and from then on they are an ordinary cache entry.

Nothing in [`FillResult`](src/engine/mod.rs) says where bytes came from, so a
derived value goes through the same writer, the same term index, the same
validity intervals, and the same insert protocol: a commit that lands between
the caller's reads and its store produces a *bounded* entry rather than a stale
one.

The second fact is the interesting one, because the obvious design — ask the
application to declare its dependencies — is what the prototype this project
replaces did, and a wrong declaration is the one way to get stale data out of an
otherwise sound cache. So dependencies are **observed** instead: a client labels
its reads with a scope id (`X-Reactor-Record`), Reactor unions the read set of
every labelled request into that scope (`frontend/scope.rs`), and the store
names the scope rather than listing terms.

A scope refuses to back a value — loudly, with a sentence — when a read
bypassed the cache, when a read was not pinned at the scope's commit (a value
spanning two snapshots is true at neither), when a read set could only be
described as `everything`, or when no read was recorded at all. `GET
/_reactor/scope/{id}` shows what a scope has seen, which is the "why will my
derived value not cache" endpoint.

One consequence worth stating: **a pinned read keeps its logical read set.** A
commit-pinned entry stores no dependencies, since nothing can change under it —
but a computation that read *through* it depends on what it read, so the
analyzer reports the terms and only the storage path drops them. Reporting
nothing there would hand back a derived value that no commit ever invalidates.

The application-facing half is [`terminusdb-cache`](../cache): `derivation! { … }`
plus `cache.get(&spec, …)`, with the scope, the pin and the key composition
handled for you. Start with its [README](../cache/README.md).

### A database per tenant

Reactor's configuration names the databases it tracks, which is right for a
handful an operator chose and wrong for an application that *creates* databases.
A room-, tenant- or publication-per-database layout has thousands of namespaces,
appearing while the process runs.

```http
POST /_reactor/namespace     {"org": "admin", "db": "room-8f31"}
DELETE /_reactor/namespace   {"org": "admin", "db": "room-8f31"}
GET /_reactor/namespace
```

Registration is idempotent (call it on the path that creates the database, or on
every request), and `[capture].auto_register` has Reactor adopt a namespace on
its first read instead. Tracking a namespace starts a capture task **and** a
writer for it; `take_writer` is once-only, so the single-writer invariant stays
structural rather than becoming something to remember. Untracking purges what
was cached and forgets the watermark, because an entry in a namespace nothing
watches would be invalidated by nothing. A namespace named in the file cannot be
untracked at run time.

Two things bound it, and both matter at this scale:

* **`[capture].max_tracked_namespaces`.** Each tracked namespace costs a capture
  task, a writer and a schema index. Over the cap, registration is **refused** —
  that database is proxied uncached, a performance loss — rather than evicting
  one something may be using, which would be a correctness risk.
* **Idle namespaces are polled rarely.** `[capture].idle_poll_interval_ms`
  applies to a namespace nothing has read for `idle_after_ms`; the read path
  records warmth and the poll driver asks for its interval *per tick*, so a
  namespace going quiet backs off without its stream being rebuilt. Staleness
  where nobody is reading costs nothing — invariant 4 again — and the first read
  after a quiet spell is a miss that goes upstream anyway.

**Why polling, and not one subscription for everything.** A `_ChangeSet` cohort
on the server is keyed
`cohort(Descriptor, Class, Operation, Selection, Mode)` — the *database* is part
of the key, and a subscription is registered against one descriptor. There is no
org-wide stream to attach to, so a database per tenant would mean one SSE
connection per tenant, against a server that caps them at **20 per user** by
default — upstream's `SubscriptionLimiter`, raisable with
`TERMINUSDB_SSE_MAX_SUBSCRIPTIONS_PER_USER`, and counted per *user*, so every
namespace Reactor subscribes to draws on one bucket.

Worse, and measured: **a slot is never returned.** Once a subscriber's client
goes away its slot is held for the life of the server process — not reclaimed
by a commit, nor by the 90s idle timeout (reproduction and diagnosis:
[terminusdb/terminusdb#2673](https://github.com/terminusdb/terminusdb/pull/2673)).
So the cap is a budget for the lifetime of the process rather than a concurrency
limit, every resubscribe spends one, and raising the env var buys a bigger
one-off allowance rather than headroom. Until upstream reclaims slots,
subscription-per-database is not a viable shape at all. Hence
`[capture].dynamic_driver = "poll"` as the default for namespaces registered at
run time, while a handful named in the file can still subscribe.

### What is *not* cacheable across databases

A composition of reads from several databases — a room's content plus chunks
from a shared library — cannot be a recorded derived value, and the reason is in
the term algebra rather than in a missing feature:

* **A `Term` carries no namespace.** `Doc(id)`, `DocField(id, prop)`, `Edge`,
  `Index` are document-relative and meaningful only inside one namespace, and
  the dependency graph is partitioned per namespace with a single writer each —
  which is what makes the fill/commit race exactly solvable. There is no way to
  say "this dies if `Doc(X)` in database A changes **or** `Doc(Y)` in database B
  changes", and no writer that could apply it.
* **A scope is one snapshot.** Reads pinned at two commits are refused, because
  a value computed across two snapshots is true at neither — and two databases
  commit independently, so "one snapshot across both" is not a thing that
  exists.

What works instead, and is better than a cross-namespace scope would be: cache
the **leaves** — each database's reads are ordinary cached reads once that
namespace is tracked — and either recompose per request (cheap: the cost was the
round trips, not the assembling), or store the composition as a value keyed on
the **revision set it was built from**, with `Dependencies::Independent`. A
composition over known revisions is immutable by construction, so it needs no
invalidation at all. That is a stronger statement than any dependency term could
make, and an application that records which revisions it composed already has
it.

### Russian-doll decomposition

Caching a document list as one response is nearly useless: a field change to any
single member throws the whole list away, and the list read is the hot path. So
a `/api/document` read that selects documents by `id`, `ids` or `type` is cached
as **one fragment per document plus a parent that holds only the ordered
membership and the framing** — design doc §5.4 as revised by R4, and the thing
the prototype this project replaces did by hand for exactly one route.

The split that makes it work is **projection versus framing**:

* *Projection* is which bytes one document renders as — `unfold`, `minimized`,
  `compress_ids`, `identifiers`, `raw_id`, `xsd`, `format`. It lives in the
  **child**'s shape.
* *Framing* is how documents are joined — NDJSON versus `as_list`, plus
  `skip`/`count` and the origin's order. It lives in the **parent**.

Three consequences, in descending order of how easy they are to break:

1. **The parent depends on membership only** — `Members(C)`, never
   `Term::Class(C)`. `Class` fires on every field change to every instance, so a
   parent holding it would be refetched by precisely the change this feature
   exists to absorb, and the cache would look correct while doing nothing. There
   is a comment saying so where it matters, because it is the easiest thing for
   someone to "fix" later.
2. **Children are shared.** A by-id read and a list read compute the *same*
   child key, so a list read warms by-id reads and vice versa. A by-id read of a
   member the list already fetched is a hit with no upstream request at all.
3. **One request, not N.** A parent with a hundred dirty children costs one
   pinned `?ids=[…]` fetch. A composition whose children cannot all be resolved
   falls back to a whole upstream fetch — never a partial body.

Framing is **learned from the origin, never assumed**: `compose.rs` keeps the
verbatim bytes before, between and after the documents it found, and refuses a
body whose separators are not uniform. Nothing in the code knows what `[` means,
which is why `minimized=false`, `as_list=true` and `unfold=true` needed no
special cases — and why `tests/decompose.rs` asserts, against a live node, that
a composed response equals the origin's bytes for every one of them.

Two findings came out of building it, both pinned by tests:

* **`?ids=` wants a JSON array.** `?ids=["Note/1","Note/2"]` works;
  `?ids=Note/1,Note/2` is a 400 (`api:JSONInvalid`). The analyzer used to split
  that parameter on commas, which produced a dependency term no commit can ever
  fire — so an `?ids=` entry was cached and then never invalidated. Stale
  forever, and invisible. Fixed, and `the_origin_wants_ids_as_a_json_array`
  keeps it fixed. (Nothing else in this workspace sends ids through the query
  string: `terminusdb-client` POSTs them in a body with
  `X-HTTP-Method-Override: GET`, which is why it went unnoticed.)
* **A field update does not move the origin's list order**, which is what makes
  the membership-only parent dependency sound. Asserted directly against the
  node in `the_origin_keeps_its_order_when_a_middle_document_changes`, rather
  than assumed.

`[cache].decompose = false` is the escape hatch: it falls back to whole-response
caching, which is unconditionally byte-faithful because the bytes are never
taken apart. Everything still passes with it off.

### What the tests actually prove, and what they don't

**Soundness is demonstrated** against a live node: answers are correct after a
commit, high-precision `xsd:decimal` responses are byte-identical through
Reactor and direct (note what that does and does not say: inserting
`0.1234567890123456789012345` gets `0.1234567890123456789` back, because the
*server* keeps ~19 significant digits. `arbitrary_precision` is doing its job —
f64 would have given `0.12345678901234568` — so the test proves Reactor adds no
corruption of its own, not that full precision survives TerminusDB), wrong credentials cannot read a populated cache,
read-your-writes holds, the poll and subscription drivers both advance the
watermark, a 5-commit gap is recovered in order, and a `reset` is handled as a
non-fast-forward.

**Precision is now demonstrated too**, against an embedded **12.1.0-rc3** server:
a commit to an unrelated document leaves a cached fragment a `hit`, so
"invalidation works" means more than "we drop everything". Getting there took
fixing a real bug that only a 12.1 run could expose — `LogEntry::parent` carries
a `ValidCommit/` prefix, and pinning a before-state read at
`…/local/commit/ValidCommit/<hash>` is rejected as `api:InvalidResourcePath`, so
every before-state read failed, so every changeset was `complete: false`, so
every commit fired `Everything`. A correct cache with no precision, and silent
about it. All commit ids now funnel through one normalizer
(`capture::commit_id_from_any`).

**Fragment-level reuse is demonstrated** on the same server: a composed list is
byte-identical to the origin's for every framing and projection we support; a
change to one member of a four-member list refills exactly one child in exactly
one upstream request; three changes still cost one request; a member the list
warmed is a hit on its first by-id read; inserting and deleting a member moves
the list without ever abandoning a composition; and reverting a change restores
the composed `ETag`, because a composed response's identity comes from its
children's hashes rather than from the spliced bytes.

What is **not** demonstrated: decomposition under concurrent writers at scale
(the single-flight path is exercised by unit tests, not by a live contention
test), and composition for anything other than `/api/document` list reads.

## Adopting it in an application

[`INTEGRATION.md`](INTEGRATION.md) is the adopter's guide: configure, run, point
a client at it, the header protocol, stating WOQL conditions, the operational
endpoints, and a staged rollout. Every command in it was run against a live
12.1 server.

## Running it

```bash
source ~/.claude/tdb-build-env.sh          # this host needs it; see CLAUDE.md
cargo run -p terminusdb-reactor -- --config crates/reactor/reactor.example.toml
```

Point your clients at Reactor's `listen` address instead of TerminusDB's, and
the load balancer at the Reactors rather than the nodes. `reactor.example.toml`
documents every knob.

Three of them bound memory, and they bound different things: `memory_budget_mb`
bounds cached **bodies**, `max_versions_per_key` bounds **versions** within one
key, and `max_tracked_keys` bounds the **number of keys** a namespace tracks.
Only the third bounds growth with the query log — and since a document list is
cached as one fragment per document, that is growth with the number of documents
read. Over the cap the least-recently-used keys are dropped, slot and dependency
index together, while the bodies stay in the content-addressed store: an
eviction costs a refill and nothing else. `reactor_keys_evicted` says whether
the working set is larger than the cap.

```bash
# A private TMPDIR is a private embedded-binary cache, which is what makes the
# integration suite reproducible — see "Known risks" for the collision it
# avoids. TERMINUSDB_SOURCE selects the fork the tests need.
mkdir -p target/reactor-tmp
TMPDIR="$PWD/target/reactor-tmp" \
TERMINUSDB_SOURCE=/path/to/terminusdb-fork \
  cargo test -p terminusdb-reactor          # from the workspace root
```

## Horizontal scaling

TerminusDB is scaled out as eventually-consistent replicas. Reactor's guarantee
is therefore **relative, and it is the only honest one**:

> Reactor is never weaker than the TerminusDB node it fronts.

Read-your-writes and monotonic reads hold **per node**. Across nodes, a request
may assert `X-Reactor-Min-Version: <commit>`; if this node has not replicated it,
Reactor will `wait`, `fail` (412, so the load balancer retries elsewhere), or
`serve-stale` with a label — configurable, and never silently pretend.

Both of those rest on `X-Reactor-Head` meaning what it says, which is why
invalidation is applied *before* the watermark is published, for every kind of
dependency including the predicates whose evaluation is the most expensive thing
in the commit path. The cost is **watermark lag**, reported as
`reactor_watermark_lag_ms` and bounded by the predicate evaluation limits: under
load the node serves a slightly older snapshot rather than a confidently wrong
current one.

State splits in two, which is what makes a shared cache optional:

- **Immutable and node-independent:** fragment bodies, content-addressed. A
  commit id means the same thing on every replica holding it, so pointing
  several nodes' `[cache].dir` at one NAS directory shares them with **no
  coherence protocol** — nothing is ever updated in place, so there is nothing
  to coordinate.
- **Node-local and mutable:** watermark, branch heads, term index, eviction
  state. Never shared.

Two nodes at different points in a branch's history hold different *subsets* of
the same immutable fragment space. They cannot hold conflicting entries for one
key, so divergence appears as "this node hasn't got that one yet" and never as
"these two nodes disagree".

On the operator's shared-disk single-writer/many-reader topology, a reader node
has no local write path, so its `_ChangeSet` subscription is expected to be
silent and **head polling is the primary capture driver there**, not a fallback.

## Reading the code

Start with `term.rs`. `Term::subsumes` is the heart of the design — a commit
fires precise terms, a fragment holds possibly coarser ones, so matching is
subsumption rather than equality, and if it is wrong data goes silently stale.
Every row of its truth table is a named test.

Then `change.rs::fire` (commit → fired terms; the reason we pay for before-state
is that it makes `Index` and `Backlink` firing exact), and
`engine/writer.rs::on_insert` — the protocol that makes the fill/apply race
*exactly* solvable rather than merely unlikely.

For the russian doll, read `compose.rs` and then `analyze::ListSpec`. The whole
feature turns on two paragraphs of doc comment: why the parent's dependency is
membership and not the class, and why the framing is learned instead of
written down.

## Known risks

- **Does replication emit change events?** On a shared-disk reader, nothing
  commits locally. Untested against a real two-node setup. Mitigated
  structurally: the head-poll driver is a first-class peer, so the worst case is
  poll-interval staleness rather than a redesign.
- **Are commit ids byte-identical across replicas?** The shared-tier design
  assumes yes (commits are content-addressed). Unverified empirically; if false,
  fragments need keying by `(node, commit)` and the shared tier collapses to
  per-node caches.
- ~~**Is `/local/commit/<id>` accepted by every read endpoint?**~~ **Resolved:**
  yes, GraphQL included (200 with correct data), and every read endpoint returns
  `TerminusDB-Data-Version`, so a fill can always be placed at a known commit.
- ~~**Schema-commit detection**~~ **Resolved:** `LogEntry.migration` *is*
  populated for a schema commit, so the detector is better than feared.
- ~~**Subdocument change reporting**~~ **Resolved on 12.1:** a subdocument
  change is attributed to the **parent** (`changed=["Resident/r1"]`, with the
  subdocument itself not mentioned), so a `Doc(parent)` dependency is invalidated
  by it — exactly what the analyzer assumes.
- ~~**Running Reactor's tests needs an upstream.**~~ **Resolved, by giving the
  suite its own temp directory.** `terminusdb-bin`'s `extract_binary` compares
  only file *size*, so two differently-built binaries overwrite the same
  `std::env::temp_dir()/terminusdb-bin-cache/terminusdb` and collide
  (`ETXTBSY`). That path is `TMPDIR`-relative, so a private `TMPDIR` is a
  private binary cache and the collision cannot happen. The full 565-test suite
  runs embedded that way (see "Running it"). The fallbacks —
  `REACTOR_TEST_UPSTREAM_PORT`, then a node already on `:6363` — are still
  there, and the size-compare bug in `crates/bin` is still there.

### Known gaps: what is designed and not built

Three of these were config knobs that parsed and did nothing. They are now
**refused at startup** with the reason, because an operator who sets
`shadow_sample_rate = 1.0` believes they switched on an audit.

| Gap | Status | Why it matters |
|---|---|---|
| **Shadow verification** (§7.4) | `shadow_sample_rate` refused above `0.0` | The only thing that would turn "we believe invalidation is sound" into "we measured it in production". The shadow read must be **pinned at the commit the entry claims validity at** — that is what makes a byte difference proof of a bug rather than a race with the origin. |
| **Eager recomputation** | `policy = "eager"` refused | Today invalidation drops an entry and the next reader pays the refill, so every write puts a latency cliff in front of the next read of a hot shape. Needs a bounded refill queue (and the queue, not the policy, is the hard part). |
| **Eager maintenance of derived values** | not present | A derived value is dropped on invalidation and recomputed by the next reader. Pushing the recomputation at a callback registered by the application would make derivations eager (Skip's eager collections) — and `terminusdb-cache`'s struct-shaped derivations exist partly so that a key can be revived into a computation, which is what eager needs. |
| **Child-dirtying for derived values** | not present | A nested derivation's terms are *inherited* by its parent, so an inner recomputation that produces identical bytes still rebuilds the outer value. The engine already backdates fragments, so the precision is there; the upward propagation is not. |
| **Delta-maintained aggregates** | not present | A count is *invalidated*, never *maintained*. The writer already decides `entered`/`left` per commit, which is exactly a Skip reducer's `add`/`remove`, so a count could survive a write with no refill at all. |
| **Push to clients** | not present | Skip's defining feature is that a client holds a live `Resource`. Reactor holds the fired-term stream already and never offers it to anyone. |
| **GraphQL composition** | not present | Decomposition is implemented for `/api/document` list reads only. A GraphQL list pays a whole refetch when one member changes, even though its per-document dependencies are tracked precisely. |
| **Warm-tier reclamation** | not present | `store/fscas` writes fragment bodies and never prunes. The in-memory tier evicts to budget; the disk tier grows. Deliberate — disk is cheap and an orphaned body is harmless — but it is unbounded. |

The full spike list, with what to measure and why, is §4 of the design doc.
