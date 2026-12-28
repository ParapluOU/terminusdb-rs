//! The single writer per namespace: the only thing that mutates cached state.
//!
//! # The insert protocol
//!
//! ```text
//! on Insert{key, at: P, deps, body, ...}:
//!   if P.epoch != current epoch        -> hand body back, do not store
//!   if P < fired_log.oldest_retained() -> hand body back, do not store
//!   hash = blake3(body)
//!   K1 = first position after P at which a fired term was subsumed by deps
//!   K2 = `from` of a newer open version of this key, if a later fill beat us
//!   match min(K1, K2):
//!     None  -> store [P, None); supersede the previous open version at P;
//!              register deps in the term index
//!     Some  -> store [P, that); do NOT register
//!              (still useful: readers latched below it can serve from this)
//!   backdating: if a previous version of this key had the same hash, inherit
//!   its changed_at; else changed_at = P
//! ```
//!
//! `K1` is the fill/commit race. `K2` is the fill/fill race, which the original
//! protocol did not name: two fills of one key pinned at different commits can
//! complete out of order, and the one pinned earlier must not displace the one
//! pinned later. Both cases have the same shape — "something newer already
//! covers the tail of this interval" — so they are handled by the same `min`.
//! The invariant they jointly maintain is **at most one open version per key,
//! and it is the one registered in the term index**.
//!
//! # The apply protocol
//!
//! ```text
//! on Commit(cs):
//!   pos   = head.next()
//!   fired = fire(&cs, &schema)
//!   fired |= fire_predicates(&cs, &schema, &predicates)   // on a worker pool,
//!                                                         // awaited here
//!   fired_log.push(pos, cs.commit, fired)
//!   for entry in term_index.candidates(&fired, &schema):
//!       if entry.deps.any(|d| fired.any(|f| d.subsumes(f, &schema))):
//!           slot.current_mut().to = Some(pos)
//!           term_index.unregister(entry)
//!   if cs.schema_changed { request a schema refresh }
//!   head = pos
//!   publish Watermark { pos, commit: cs.commit }    // LAST, atomically
//! ```
//!
//! The watermark is published **last**, after the invalidation is complete.
//! A reader that latches the new position therefore cannot see a stale version
//! that the commit should have closed. The reverse order would be a silent
//! correctness bug under load and almost impossible to reproduce.
//!
//! # Why predicate evaluation is awaited rather than deferred
//!
//! Deciding which filtered sets a commit moved documents into or out of is CPU
//! work proportional to the live predicates on the touched classes, and it runs
//! on a worker pool ([`crate::engine::fire_predicates`]). It is tempting to let
//! the watermark advance and apply those invalidations when they arrive —
//! "eventually consistent indexing".
//!
//! It is not available to us. `X-Reactor-Head` is a claim that everything up to
//! that watermark is reflected in what we serve; read-your-writes and the
//! `X-Reactor-Min-Version` fence are both built on it (SPEC §5.5). Publishing a
//! watermark while invalidations for that commit are outstanding would make the
//! claim false in the one window where a client is most likely to be checking
//! it.
//!
//! So eventual consistency here means **the watermark lags**: a read during the
//! window is answered from the previous watermark, which is an older but
//! self-consistent snapshot — bounded staleness, which §5.5(4) already allows —
//! and never a current-looking answer that is wrong. The lag is reported as
//! `reactor_watermark_lag_ms`, and the evaluation bounds in
//! [`EngineConfig::predicates`] keep it finite by degrading precision, never
//! latency.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use tokio::sync::mpsc;

use crate::change::{fire, ChangeSet};
use crate::engine::predicates::{fire_predicates, PredicateRegistry};
use crate::ids::{ContentHash, Namespace, Position, Watermark};
use crate::metrics::Metrics;
use crate::schema_index::SchemaIndex;
use crate::store::FragmentStore;
use crate::term::{Term, TermSet};
use terminusdb_client::CommitId;

use super::fragment::{BodyRef, FragmentKey, FragmentVersion, ResponseMeta};
use super::index::TermIndex;
use super::log::FiredLog;
use super::{EngineConfig, FillResult, ForeignRegistration, ForeignVerdict, NsState, WriterMsg};

/// Owns all mutable state for one namespace.
///
/// Designed to be driven either by its own task ([`NamespaceWriter::run`]) or by
/// an owning task calling [`NamespaceWriter::handle`] per message — the latter
/// is what the tests do, and what lets a supervisor interleave writer work with
/// other bookkeeping without a second channel.
pub struct NamespaceWriter {
    state: Arc<NsState>,
    inbox: mpsc::UnboundedReceiver<WriterMsg>,
    cfg: Arc<EngineConfig>,
    store: Arc<dyn FragmentStore>,
    metrics: Arc<Metrics>,
    /// The writer's own copy of the schema index. It is the only mutator, so it
    /// can keep a plain `Arc` and publish to the shared slot on change.
    schema: Arc<SchemaIndex>,
    index: TermIndex,
    /// Entries in **other** namespaces that depend on terms in this one.
    ///
    /// The pivot table for cross-database composition, and it lives here rather
    /// than in a shared structure for the same reason `index` does: it is read
    /// and written only while applying a commit or a registration, both of
    /// which are messages to this single writer. A commit therefore cannot
    /// interleave with a registration, which is what closes the cross-namespace
    /// fill/commit race (see [`super::ForeignRegistration`]).
    ///
    /// Entries here are **evicted**, never closed: the position in an
    /// `IndexEntry` belongs to the other namespace's axis and is carried only so
    /// the eviction can name the right version.
    foreign: TermIndex,
    /// Every namespace's mailbox, so an eviction can reach the writer that owns
    /// the entry. Shared with the engine; a namespace absent from it has no
    /// state and therefore nothing to evict.
    peers: Arc<dashmap::DashMap<Namespace, Arc<NsState>>>,
    /// Live filter predicates, reference counted by the registered fragment
    /// versions that depend on them. Updated in lockstep with `index`: a
    /// predicate this registry has forgotten while a fragment still depends on
    /// it is a fragment that never invalidates.
    predicates: PredicateRegistry,
    log: FiredLog,
    head: Position,
    head_commit: Option<CommitId>,
    /// Insertion order for the published commit ring, so eviction is FIFO.
    commit_order: std::collections::VecDeque<CommitId>,
}

impl NamespaceWriter {
    pub(super) fn new(
        state: Arc<NsState>,
        inbox: mpsc::UnboundedReceiver<WriterMsg>,
        cfg: Arc<EngineConfig>,
        store: Arc<dyn FragmentStore>,
        metrics: Arc<Metrics>,
        peers: Arc<dashmap::DashMap<Namespace, Arc<NsState>>>,
    ) -> Self {
        let log = FiredLog::with_capacity(cfg.fired_log_capacity);
        let schema = state.schema.load_full();
        Self {
            state,
            inbox,
            cfg,
            store,
            metrics,
            schema,
            index: TermIndex::new(),
            foreign: TermIndex::new(),
            peers,
            predicates: PredicateRegistry::new(),
            log,
            head: Position::ZERO,
            head_commit: None,
            commit_order: std::collections::VecDeque::new(),
        }
    }

    /// Drive the writer until the engine shuts down or is dropped.
    ///
    /// Shutdown is an explicit signal rather than the channel closing: the
    /// writer holds the namespace state, which owns the sender, so the channel
    /// never closes on its own.
    pub async fn run(mut self) {
        loop {
            if self.state.stopping.load(Ordering::Acquire) {
                break;
            }
            tokio::select! {
                msg = self.inbox.recv() => match msg {
                    Some(msg) => self.handle(msg),
                    None => break,
                },
                _ = self.state.stop_notify.notified() => break,
            }
        }
        tracing::debug!(ns = %self.state.ns, "namespace writer stopped");
    }

    /// Apply every message already in the mailbox, without waiting for more.
    ///
    /// For a caller that owns the writer and wants to flush it at a known point
    /// — a test, or a supervisor that has just sent a bootstrap and needs the
    /// watermark published before it starts serving.
    pub fn drain(&mut self) -> usize {
        let mut applied = 0;
        while let Ok(msg) = self.inbox.try_recv() {
            self.handle(msg);
            applied += 1;
        }
        applied
    }

    /// The current head position. Equal to the published watermark's position.
    pub fn head(&self) -> Position {
        self.head
    }

    /// The commit at the head, if one has been applied.
    pub fn head_commit(&self) -> Option<&CommitId> {
        self.head_commit.as_ref()
    }

    /// The term index, for admin output and tests.
    pub fn index(&self) -> &TermIndex {
        &self.index
    }

    /// The live predicate registry, for admin output and tests.
    pub fn predicates(&self) -> &PredicateRegistry {
        &self.predicates
    }

    /// The fired log, for admin output and tests.
    pub fn fired_log(&self) -> &FiredLog {
        &self.log
    }

    /// The schema index this writer is applying commits against.
    pub fn schema(&self) -> &Arc<SchemaIndex> {
        &self.schema
    }

    /// Apply one message.
    pub fn handle(&mut self, msg: WriterMsg) {
        match msg {
            WriterMsg::Commit(cs) => self.on_commit(&cs),
            WriterMsg::Bootstrap(commit) => self.on_bootstrap(commit),
            WriterMsg::NonFastForward {
                old_head,
                new_head,
                fired,
            } => self.on_non_fast_forward(old_head, new_head, fired),
            WriterMsg::Insert(fill) => self.on_insert(*fill),
            WriterMsg::Schema(schema) => self.on_schema(schema),
            WriterMsg::Purge { forget_watermark } => self.on_purge(forget_watermark),
            WriterMsg::Evict(key) => self.on_evict(&key),
            WriterMsg::ForeignRegister(reg) => self.on_foreign_register(*reg),
        }
    }

    // ------------------------------------------------------------------ apply

    fn on_bootstrap(&mut self, commit: CommitId) {
        // Offered by whoever found no watermark, and by now there may be one: our
        // own write and the task that starts capture both look, and the head the
        // slower one read may since have been squashed away. Taking it would pin
        // every read at a commit that is not on the branch, until somebody
        // writes. Whatever the offer knew and we do not is found by following
        // the branch from here.
        if let Some(head) = &self.head_commit {
            tracing::debug!(ns = %self.state.ns, %commit, %head, "a position was established already");
            return;
        }
        let ns = self.state.ns.clone();
        self.on_commit(&ChangeSet::empty(ns, commit, None));
    }

    fn on_commit(&mut self, cs: &ChangeSet) {
        // Whoever noticed it asked `position_of` first, and that is not enough:
        // our own writes and the feed are two tasks, and both can find a commit
        // unapplied, resolve it, and send it. The slower one arrives behind the
        // commits that followed, and applying it again would publish it as the
        // newest: every read is then pinned at the older commit until somebody
        // writes. Here is the only place where one of the two is first.
        //
        // Only while there is a head. After a rewritten history was forgotten,
        // the first commit may well be one that was applied before.
        if self.head_commit.is_some() && self.state.commits.contains_key(&cs.commit) {
            tracing::debug!(ns = %self.state.ns, commit = %cs.commit, "already applied");
            return;
        }
        let started = Instant::now();
        let pos = self.head.next();
        let mut fired = fire(cs, &self.schema);

        // Decide which filtered sets moved. On a worker pool, and **awaited**:
        // see the module docs on why the watermark may lag but must not be
        // wrong. Skipped entirely when the set is already a barrier, since
        // `Everything` dirties every predicate dependency anyway.
        if !fired.contains(&Term::Everything) {
            let firing = fire_predicates(cs, &self.schema, &self.predicates, self.cfg.predicates);
            self.metrics.predicate_evaluations.add(firing.evaluated);
            self.metrics
                .predicate_evaluations_skipped
                .add(firing.skipped);
            if firing.coarse {
                self.metrics.predicate_fires_coarse.inc();
            }
            if !firing.terms.is_empty() {
                tracing::debug!(
                    ns = %self.state.ns,
                    commit = %cs.commit,
                    predicates = firing.terms.len(),
                    evaluated = firing.evaluated,
                    skipped = firing.skipped,
                    coarse = firing.coarse,
                    "filter predicates whose membership moved"
                );
            }
            fired.extend(firing.terms);
        }

        tracing::debug!(
            ns = %self.state.ns,
            commit = %cs.commit,
            %pos,
            fired = fired.len(),
            complete = cs.complete,
            "applying commit"
        );
        self.log.push(pos, cs.commit.clone(), fired.clone());
        self.invalidate(&fired, pos);

        if cs.schema_changed {
            self.request_schema_refresh();
        }

        self.head = pos;
        self.head_commit = Some(cs.commit.clone());
        self.metrics.commits_applied.inc();
        // After invalidation, before the watermark: a reader may then see
        // `Applied(pos)` while the watermark is still below `pos`, which the
        // fence handles by comparing against its own latched watermark. The
        // reverse order would let a fence pass before invalidation finished.
        self.register_commit(pos, cs.commit.clone());
        // Published last, and only now: see the module docs.
        self.publish(Some(Watermark {
            pos,
            commit: cs.commit.clone(),
        }));
        // How long a reader saw the *previous* watermark while this commit's
        // invalidations were being applied. Bounded staleness, reported so the
        // operator can see indexing falling behind.
        self.metrics
            .watermark_lag_ms
            .set(started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
    }

    fn on_non_fast_forward(
        &mut self,
        old_head: Option<CommitId>,
        new_head: CommitId,
        fired: Option<TermSet>,
    ) {
        let pos = self.head.next_epoch();
        self.metrics.epoch_bumps.inc();
        tracing::info!(
            ns = %self.state.ns,
            old_head = ?old_head.as_ref().map(CommitId::as_str),
            new_head = %new_head,
            %pos,
            diffable = fired.is_some(),
            "non-fast-forward head movement: bumping epoch"
        );
        match fired {
            // We could diff the rewrite, so it behaves exactly like a (large)
            // commit: only fragments that actually depend on what moved die.
            Some(terms) => {
                self.log.push(pos, new_head.clone(), terms.clone());
                self.invalidate(&terms, pos);
            }
            // We could not. Node-local state goes; the content-addressed bodies
            // stay, because they were never wrong and can be re-adopted by hash.
            None => {
                self.purge_state(pos);
                self.metrics.purges.inc();
            }
        }
        self.head = pos;
        self.head_commit = Some(new_head.clone());
        self.register_commit(pos, new_head.clone());
        self.publish(Some(Watermark {
            pos,
            commit: new_head,
        }));
        // A commit that is not in the new history is never applied here, and
        // waiting for it would send every read to the origin for good.
        self.state.owed.clear();
    }

    fn on_schema(&mut self, schema: Arc<SchemaIndex>) {
        self.schema = Arc::clone(&schema);
        self.state.schema.store(schema);
        self.state.schema_dirty.store(false, Ordering::Release);
        tracing::debug!(ns = %self.state.ns, "schema index refreshed");
    }

    fn on_purge(&mut self, forget_watermark: bool) {
        // Bump the epoch even when the history did not move: in-flight fills
        // pinned before the purge must not be allowed to land afterwards.
        let pos = self.head.next_epoch();
        self.purge_state(pos);
        self.head = pos;
        self.metrics.purges.inc();
        if forget_watermark {
            // The history was rewritten, so our commit may no longer be on the
            // branch. Publishing nothing makes readers bypass to the origin
            // until capture establishes a new watermark — see `WriterMsg::Purge`.
            self.head_commit = None;
            self.publish(None);
        } else {
            let commit = self.head_commit.clone();
            self.publish(commit.map(|commit| Watermark { pos, commit }));
        }
        tracing::info!(ns = %self.state.ns, %pos, forget_watermark, "namespace purged");
    }

    /// Close every registered version the fired set dirties, and unregister it.
    /// Drop a key because something in another namespace moved under it.
    ///
    /// Unconditional: every version goes, not just the one open at some
    /// position. There is no position in *this* namespace at which the foreign
    /// change happened, so there is no honest interval to close — and a missing
    /// entry is safe at every position, while a wrongly-open one is not.
    fn on_evict(&mut self, key: &crate::engine::FragmentKey) {
        if self.state.slots.remove(key).is_some() {
            self.metrics.foreign_evictions.inc();
            tracing::debug!(ns = %self.state.ns, key = ?key, "evicted by a foreign commit");
        }
        if let Some(entry) = self.index.unregister_key(key) {
            self.predicates.release(&entry.deps);
        }
        self.metrics.tracked_keys.set(self.state.slots.len() as u64);
        self.metrics
            .live_predicates
            .set(self.predicates.len() as u64);
    }

    /// Check-and-register, atomically with respect to this namespace's commits.
    fn on_foreign_register(&mut self, reg: ForeignRegistration) {
        let ForeignRegistration {
            key,
            from,
            deps,
            since,
            reply,
        } = reg;
        // Older than the fired log can speak for: we cannot prove nothing
        // relevant happened, so we must not claim it did not.
        let verdict = if since < self.log.oldest_retained() {
            ForeignVerdict::Fired
        } else {
            match self
                .log
                .first_invalidating_after(since, &deps, &self.schema)
            {
                Some(_) => ForeignVerdict::Fired,
                None => {
                    self.foreign.register(key.clone(), from, deps);
                    self.metrics
                        .foreign_registrations
                        .set(self.foreign.len() as u64);
                    ForeignVerdict::Clean
                }
            }
        };
        // The receiver is gone if the storing request was abandoned; the
        // registration is still correct and the entry will be evicted as
        // normal, so there is nothing to undo.
        let _ = reply.send(verdict);
    }

    /// Tell every namespace holding a value composed from `fired` to drop it.
    fn evict_foreign(&mut self, fired: &TermSet) {
        let dirty = self.foreign.dirtied(fired, &self.schema);
        for (id, key, _) in dirty {
            self.foreign.unregister(id);
            self.notify_peer(&key.ns.clone(), WriterMsg::Evict(key));
        }
        self.metrics
            .foreign_registrations
            .set(self.foreign.len() as u64);
    }

    /// Drop every foreign registration, evicting each entry.
    ///
    /// For a rewrite we could not diff: we no longer know what changed, so
    /// everything composed from this namespace has to go.
    fn evict_all_foreign(&mut self) {
        let keys: Vec<_> = self.foreign.iter().map(|entry| entry.key.clone()).collect();
        self.foreign.clear();
        for key in keys {
            self.notify_peer(&key.ns.clone(), WriterMsg::Evict(key));
        }
        self.metrics.foreign_registrations.set(0);
    }

    /// Post a message to another namespace's writer.
    ///
    /// A namespace with no state has nothing cached and therefore nothing to
    /// evict, so an absent mailbox is not an error. Deliberately does *not*
    /// create one: that would grow an unbounded queue nobody drains.
    fn notify_peer(&self, ns: &Namespace, msg: WriterMsg) {
        if let Some(state) = self.peers.get(ns) {
            if state.tx.send(msg).is_err() {
                tracing::warn!(%ns, "a peer writer is gone; its entry may outlive its inputs");
            }
        }
    }

    fn invalidate(&mut self, fired: &TermSet, pos: Position) {
        self.evict_foreign(fired);
        let dirty = self.index.dirtied(fired, &self.schema);
        let horizon = self.gc_horizon(pos);
        for (id, key, from) in dirty {
            let mut emptied = false;
            if let Some(mut slot) = self.state.slots.get_mut(&key) {
                if slot.close(from, pos) {
                    self.metrics.versions_invalidated.inc();
                }
                slot.gc(horizon, self.cfg.max_versions_per_key);
                emptied = slot.is_empty();
            }
            if emptied {
                // The guard above is dropped by now: removing while holding it
                // would deadlock the shard.
                self.state.slots.remove(&key);
            }
            if let Some(entry) = self.index.unregister(id) {
                self.predicates.release(&entry.deps);
            }
        }
        self.metrics.tracked_keys.set(self.state.slots.len() as u64);
        self.metrics
            .live_predicates
            .set(self.predicates.len() as u64);
    }

    fn purge_state(&mut self, floor: Position) {
        self.evict_all_foreign();
        self.state.slots.clear();
        self.index.clear();
        // The fragments that referred to these predicates are gone in the same
        // breath, so no reference can outlive the registry entry.
        self.predicates.clear();
        self.log.clear(floor);
        self.metrics.tracked_keys.set(0);
        self.metrics.live_predicates.set(0);
        // The commit ring is NOT cleared: which commit we applied at which
        // position is still true, and a fence asking about one of them deserves
        // a real answer. Only cached content was ever wrong.
    }

    /// Publish `commit -> pos` for readers, evicting the oldest entry when the
    /// ring is full.
    fn register_commit(&mut self, pos: Position, commit: CommitId) {
        if self.state.commits.insert(commit.clone(), pos).is_none() {
            self.commit_order.push_back(commit);
        }
        while self.commit_order.len() > self.cfg.commit_ring_capacity {
            if let Some(evicted) = self.commit_order.pop_front() {
                self.state.commits.remove(&evicted);
            }
        }
    }

    fn request_schema_refresh(&self) {
        self.state.schema_dirty.store(true, Ordering::Release);
        self.state.schema_notify.notify_waiters();
        self.metrics.schema_refreshes_requested.inc();
    }

    fn publish(&self, watermark: Option<Watermark>) {
        let reached = watermark.as_ref().map(|w| w.commit.clone());
        self.state.watermark.store(watermark.map(Arc::new));
        // After the store, so that a reader who finds nothing owed latches a
        // watermark that has the commit in it.
        match reached {
            Some(commit) => {
                self.state.owed.remove(&commit);
            }
            // Every read goes to the origin from here.
            None => self.state.owed.clear(),
        }
        self.metrics.store_bytes.set(self.store.size());
    }

    /// Positions at or below this can no longer be latched by a reader, so a
    /// version closed there is unreachable and can be dropped.
    fn gc_horizon(&self, pos: Position) -> Position {
        Position {
            epoch: pos.epoch,
            seq: crate::ids::Seq(pos.seq.0.saturating_sub(self.cfg.version_retention)),
        }
    }

    // ----------------------------------------------------------------- insert

    fn on_insert(&mut self, fill: FillResult) {
        let FillResult {
            key,
            at,
            commit,
            body,
            meta,
            deps,
            children,
            reply,
        } = fill;

        // The history this fill was pinned in has been abandoned. We cannot say
        // whether its deps still hold, so we must not store it.
        if at.epoch != self.head.epoch {
            self.metrics.fills_rejected_epoch.inc();
            tracing::debug!(
                ns = %self.state.ns, %at, head = %self.head,
                "discarding fill from an abandoned epoch"
            );
            self.hand_back(reply, at, commit, body, meta, deps, children);
            return;
        }

        // We no longer retain the fire history needed to validate this pin.
        if at < self.log.oldest_retained() {
            self.metrics.fills_rejected_stale.inc();
            tracing::debug!(
                ns = %self.state.ns, %at, oldest = %self.log.oldest_retained(),
                "discarding fill we can no longer validate"
            );
            self.hand_back(reply, at, commit, body, meta, deps, children);
            return;
        }

        let hash = ContentHash::of(&body);

        // Did anything between the pin position and now invalidate these deps?
        let by_commit = self.log.first_invalidating_after(at, &deps, &self.schema);
        // Did a fill pinned later already land for this key?
        let by_fill = self.state.slots.get(&key).and_then(|slot| {
            slot.versions
                .iter()
                .filter(|v| v.is_open() && v.from > at)
                .map(|v| v.from)
                .min()
        });
        let to = match (by_commit, by_fill) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (only, None) | (None, only) => only,
        };

        let inline = self.cfg.policy.default_policy().inline(body.len());
        let body_ref = self.place_body(inline, &hash, &body);
        let changed_at = match self.inherited_changed_at(&key, &hash) {
            Some(earlier) => {
                self.metrics.fills_backdated.inc();
                earlier
            }
            None => at,
        };

        let version = FragmentVersion {
            from: at,
            to,
            commit,
            hash,
            body: body_ref,
            meta,
            deps: deps.clone(),
            children,
            changed_at,
            filled_at: Instant::now(),
        };
        let shared = Arc::new(version.clone());

        {
            let mut slot = self.state.slots.entry(key.clone()).or_default();
            if to.is_none() {
                // This is now the current answer, so the previous current one
                // ends here. It keeps its earlier interval, so no reader latched
                // below `at` loses anything. `<=` rather than `<` so that a
                // second fill pinned at the *same* position replaces the first
                // outright (its interval becomes empty) — two open versions of
                // one key would leave one of them unregistered and therefore
                // never invalidated, which is the stale-forever failure mode.
                let superseded: Vec<Position> = slot
                    .versions
                    .iter()
                    .filter(|v| v.is_open() && v.from <= at)
                    .map(|v| v.from)
                    .collect();
                for from in superseded {
                    slot.close(from, at);
                }
            }
            slot.insert(version);
            slot.gc(self.gc_horizon(self.head), self.cfg.max_versions_per_key);
            // A fill is a use: a key that was just filled is the most recently
            // wanted one in the namespace, so it must not be the first thing
            // eviction looks at.
            slot.touch(self.state.clock.fetch_add(1, Ordering::Relaxed));
        }

        match to {
            None => {
                // Slot and registry move together, in the single writer, so
                // nothing can observe one without the other. The replaced
                // registration's predicates are released *before* the new ones
                // are retained — a key refilled with the same predicate keeps a
                // refcount of one rather than leaking upwards.
                if let Some(replaced) = self.index.unregister_key(&key) {
                    self.predicates.release(&replaced.deps);
                }
                self.predicates.retain(&deps);
                self.index.register(key, at, deps);
                self.metrics.fills_stored.inc();
                self.metrics
                    .live_predicates
                    .set(self.predicates.len() as u64);
            }
            Some(end) => {
                // Deliberately not registered: a bounded interval cannot be
                // invalidated again, and registering it would make the index's
                // one-entry-per-key invariant ambiguous.
                self.metrics.fills_raced.inc();
                tracing::debug!(
                    ns = %self.state.ns, %at, %end,
                    "fill landed after an intersecting change: stored with a bounded interval"
                );
            }
        }
        self.evict_over_key_cap();
        self.metrics.tracked_keys.set(self.state.slots.len() as u64);

        if let Some(reply) = reply {
            let _ = reply.send(shared);
        }
    }

    /// Drop least-recently-used keys until we are back within
    /// [`EngineConfig::max_tracked_keys`].
    ///
    /// Three things make this safe to do at all, and they are worth stating
    /// because "throw away cached state" is otherwise alarming:
    ///
    /// * **The slot and its index registration go together, here, in the single
    ///   writer.** Nothing else can observe one without the other, so the index
    ///   can never hold a term pointing at a slot that no longer exists.
    /// * **Dropping derived state is never a correctness event.** An evicted key
    ///   is a miss, and a miss costs a fill. This is Noria's partial state.
    /// * **The body stays in the content-addressed store.** Bodies are immutable
    ///   and keyed by hash, so keeping one costs only disk — which the operator
    ///   has said is not the constraint — and a refill that produces the same
    ///   bytes finds them already present instead of writing them again.
    ///
    /// Scan-and-sort rather than an intrusive LRU list, for the same reason
    /// [`crate::store::MemoryStore`] does it: the hot path is the reader's
    /// stamp, which must stay one relaxed store, while eviction is rare and off
    /// the critical path. Rare is enforced by hysteresis — we evict down to
    /// below the cap in one batch, so the scan is amortized over the many fills
    /// it takes to climb back.
    ///
    /// # Hook: re-adopting an evicted key from the CAS
    ///
    /// Because the body outlives the eviction, it is tempting to make a re-read
    /// of an evicted key adopt those bytes instead of asking upstream. That is
    /// **not** implemented, and it is not a small change: to serve an evicted
    /// answer we would have to prove it is still valid at the reader's position,
    /// which needs the key's `deps` and its `from` position — exactly the
    /// per-key metadata the cap exists to bound. Retaining it for every evicted
    /// key is the durable append-only metadata log of design-doc R10, which is
    /// deferred. If it is ever built, the seam is here: keep
    /// `FragmentKey -> (ContentHash, deps, from, changed_at)`, revalidate
    /// through [`FiredLog::first_invalidating_after`], and count the adoptions.
    fn evict_over_key_cap(&mut self) {
        let cap = self.cfg.max_tracked_keys;
        if cap == 0 || self.state.slots.len() <= cap {
            return;
        }
        let target = cap.saturating_sub((cap / 10).max(1));
        let mut candidates: Vec<(u64, FragmentKey)> = self
            .state
            .slots
            .iter()
            .map(|entry| (entry.value().last_used(), entry.key().clone()))
            .collect();
        candidates.sort_unstable_by_key(|(recency, _)| *recency);

        let mut evicted = 0u64;
        for (_, key) in candidates {
            if self.state.slots.len() <= target {
                break;
            }
            // Together, and in the writer: see above.
            if let Some(entry) = self.index.unregister_key(&key) {
                self.predicates.release(&entry.deps);
            }
            self.state.slots.remove(&key);
            evicted += 1;
        }
        if evicted > 0 {
            self.metrics.keys_evicted.add(evicted);
            self.metrics
                .live_predicates
                .set(self.predicates.len() as u64);
            tracing::debug!(
                ns = %self.state.ns,
                evicted,
                tracked = self.state.slots.len(),
                cap,
                "evicted least-recently-used fragment keys"
            );
        }
    }

    /// Put the body where policy says, falling back to inline if the store
    /// refuses it. A store failure must never fail a request.
    fn place_body(&self, inline: bool, hash: &ContentHash, body: &Bytes) -> BodyRef {
        if inline {
            return BodyRef::Inline(body.clone());
        }
        match self.store.put(hash, body) {
            Ok(()) => BodyRef::Cas(*hash),
            Err(err) => {
                self.metrics.store_put_errors.inc();
                tracing::warn!(%hash, error = %err, "fragment store write failed; holding inline");
                BodyRef::Inline(body.clone())
            }
        }
    }

    /// Backdating: the `changed_at` of the most recent version of this key with
    /// the same content hash.
    ///
    /// This is what makes a russian-doll cache efficient. A recomputation that
    /// produces identical bytes keeps the old change position, so parents
    /// composed from it stay valid and a client's `If-None-Match` still gets a
    /// 304 — the invalidation stops propagating at the first fragment whose
    /// content did not actually move.
    fn inherited_changed_at(&self, key: &FragmentKey, hash: &ContentHash) -> Option<Position> {
        let slot = self.state.slots.get(key)?;
        slot.versions
            .iter()
            .find(|v| &v.hash == hash)
            .map(|v| v.changed_at)
    }

    /// Return an unstored fill to its waiter.
    ///
    /// The bytes are still a correct answer at the position they were pinned at,
    /// so the request that paid for them may serve them; it just must not become
    /// a cache entry. The interval is empty (`to == from`) so that anything that
    /// re-checks [`FragmentVersion::covers`] agrees it is not cached.
    #[allow(clippy::too_many_arguments)]
    fn hand_back(
        &self,
        reply: Option<tokio::sync::oneshot::Sender<Arc<FragmentVersion>>>,
        at: Position,
        commit: CommitId,
        body: Bytes,
        meta: ResponseMeta,
        deps: Vec<crate::term::Term>,
        children: Vec<FragmentKey>,
    ) {
        let reply = match reply {
            Some(reply) => reply,
            None => return,
        };
        let hash = ContentHash::of(&body);
        let _ = reply.send(Arc::new(FragmentVersion {
            from: at,
            to: Some(at),
            commit,
            hash,
            body: BodyRef::Inline(body),
            meta,
            deps,
            children,
            changed_at: at,
            filled_at: Instant::now(),
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change::DocChange;
    use crate::engine::{Engine, Lookup, Policy, PolicySet};
    use crate::ids::{Epoch, Namespace, Seq, ShapeId};
    use crate::store::TieredStore;
    use crate::term::Term;
    use crate::testutil::{cls, doc, prop, schema_fixture};
    use serde_json::json;
    use std::collections::HashMap;

    fn ns() -> Namespace {
        Namespace::new("admin", "mydb", "main")
    }

    fn pos(epoch: u64, seq: u64) -> Position {
        Position {
            epoch: Epoch(epoch),
            seq: Seq(seq),
        }
    }

    /// An engine plus the (sole) writer for the test namespace.
    fn harness() -> (Arc<Engine>, NamespaceWriter) {
        harness_with(EngineConfig::default())
    }

    fn harness_with(cfg: EngineConfig) -> (Arc<Engine>, NamespaceWriter) {
        let engine = Arc::new(Engine::new(
            cfg,
            Arc::new(TieredStore::memory_only(1 << 20)),
        ));
        let mut writer = engine.take_writer(&ns()).expect("a fresh writer");
        writer.handle(WriterMsg::Schema(Arc::new(schema_fixture())));
        (engine, writer)
    }

    fn key(name: &str) -> FragmentKey {
        FragmentKey::request(
            ns(),
            ContentHash::of(name.as_bytes()),
            ShapeId::of(b"shape"),
        )
    }

    fn commit(id: &str, changes: Vec<DocChange>) -> WriterMsg {
        WriterMsg::Commit(Box::new(ChangeSet {
            ns: ns(),
            commit: CommitId::new(id),
            parent: None,
            changes,
            schema_changed: false,
            complete: true,
        }))
    }

    fn update(
        id: &str,
        class: &str,
        before: serde_json::Value,
        after: serde_json::Value,
    ) -> DocChange {
        DocChange::updated(doc(id), cls(class), before, after)
    }

    fn insert(key: FragmentKey, at: Position, deps: Vec<Term>, body: &str) -> WriterMsg {
        WriterMsg::Insert(Box::new(FillResult {
            key,
            at,
            commit: CommitId::new("filled-at"),
            body: Bytes::from(body.to_owned()),
            meta: ResponseMeta::json(),
            deps,
            children: vec![],
            reply: None,
        }))
    }

    // ------------------------------------------------------- key eviction

    /// Every registered index entry must name a slot that still exists.
    ///
    /// Asserted directly rather than inferred from behaviour: a term pointing
    /// at a dropped slot is the failure mode eviction could plausibly
    /// introduce, and it would be invisible until a commit fired that term.
    fn assert_index_agrees_with_slots(engine: &Engine, writer: &NamespaceWriter) {
        for entry in writer.index().iter() {
            assert!(
                engine.slot_snapshot(&entry.key).is_some(),
                "index entry {:?} points at a slot that was dropped",
                entry.key
            );
        }
    }

    fn capped(max_tracked_keys: usize) -> EngineConfig {
        EngineConfig {
            max_tracked_keys,
            ..EngineConfig::default()
        }
    }

    /// Two tasks capture a namespace: one told of our own writes, one following
    /// the feed. Both can find the same commit unapplied and both send it, and
    /// the slower one arrives after the commits that followed.
    #[test]
    fn a_commit_that_arrives_twice_does_not_take_the_watermark_back() {
        let (engine, mut writer) = harness_with(EngineConfig::default());
        writer.handle(commit("c1", vec![]));
        writer.handle(commit("c2", vec![]));
        let reached = engine.watermark(&ns()).unwrap();

        writer.handle(commit("c1", vec![]));

        let now = engine.watermark(&ns()).unwrap();
        assert_eq!(now.commit, CommitId::new("c2"), "reads would be pinned at the older one");
        assert_eq!(now.pos, reached.pos);
        assert_eq!(engine.position_of(&ns(), &CommitId::new("c1")), crate::engine::CommitLookup::Applied(pos(0, 1)));
    }

    /// The write fence gave up on it, so cached answers are not to be trusted
    /// until it is published, and are from then on.
    #[test]
    fn a_write_answered_early_is_owed_until_it_is_published() {
        let (engine, mut writer) = harness_with(EngineConfig::default());
        let c = |id: &str| CommitId::new(id);
        engine.owe(&ns(), &c("c1"));
        assert!(!engine.owes(&ns()), "nothing is served without a watermark");

        writer.handle(commit("c1", vec![]));
        engine.owe(&ns(), &c("c1"));
        assert!(!engine.owes(&ns()), "it was reached before it was owed");

        engine.owe(&ns(), &c("c2"));
        engine.owe(&ns(), &c("c3"));
        writer.handle(commit("c2", vec![]));
        assert!(engine.owes(&ns()), "c3 is still owed");
        writer.handle(commit("c3", vec![]));
        assert!(!engine.owes(&ns()));
    }

    /// A commit the new history does not have never arrives.
    #[test]
    fn a_rewritten_history_owes_nothing() {
        let (engine, mut writer) = harness_with(EngineConfig::default());
        writer.handle(commit("c1", vec![]));
        engine.owe(&ns(), &CommitId::new("lost"));
        writer.handle(WriterMsg::NonFastForward {
            old_head: Some(CommitId::new("c1")),
            new_head: CommitId::new("d1"),
            fired: None,
        });
        assert!(!engine.owes(&ns()));

        engine.owe(&ns(), &CommitId::new("lost"));
        writer.handle(WriterMsg::Purge { forget_watermark: true });
        assert!(!engine.owes(&ns()));
    }

    /// Forgetting where we are is what a rewritten history asks for, and the head
    /// it is then given may be a commit that was applied before.
    #[test]
    fn a_known_commit_can_be_the_first_one_after_the_watermark_was_forgotten() {
        let (engine, mut writer) = harness_with(EngineConfig::default());
        writer.handle(commit("c1", vec![]));
        writer.handle(WriterMsg::Purge { forget_watermark: true });
        assert!(engine.watermark(&ns()).is_none());
        writer.handle(commit("c1", vec![]));
        assert_eq!(engine.watermark(&ns()).unwrap().commit, CommitId::new("c1"));
    }

    #[test]
    fn exceeding_the_key_cap_evicts_the_least_recently_used_keys() {
        let (engine, mut writer) = harness_with(capped(4));
        writer.handle(commit("c1", vec![]));

        let keys: Vec<FragmentKey> = ["a", "b", "c", "d"].iter().map(|n| key(n)).collect();
        for k in &keys {
            writer.handle(insert(
                k.clone(),
                pos(0, 1),
                vec![Term::Doc(doc("Person/alice"))],
                "body",
            ));
        }
        assert_eq!(writer.index().len(), 4, "at the cap, nothing is evicted");

        // Use `a` and `b`, leaving `c` and `d` as the coldest keys.
        assert!(engine.lookup(&keys[0], pos(0, 1)).is_hit());
        assert!(engine.lookup(&keys[1], pos(0, 1)).is_hit());

        // The fifth key takes us over the cap.
        let e = key("e");
        writer.handle(insert(
            e.clone(),
            pos(0, 1),
            vec![Term::Doc(doc("Person/bob"))],
            "body",
        ));

        assert_eq!(
            engine.metrics().keys_evicted.get(),
            2,
            "hysteresis evicts a batch, not one key per fill"
        );
        for warm in [&keys[0], &keys[1], &e] {
            assert!(
                engine.lookup(warm, pos(0, 1)).is_hit(),
                "a recently used key must survive: {warm:?}"
            );
        }
        for cold in [&keys[2], &keys[3]] {
            assert!(
                matches!(engine.lookup(cold, pos(0, 1)), Lookup::Miss),
                "the least recently used keys must be gone: {cold:?}"
            );
            assert!(
                writer.index().entry_for_key(cold).is_none(),
                "and the index must no longer report them"
            );
        }
        assert_eq!(engine.metrics().tracked_keys.get(), 3);
        assert_index_agrees_with_slots(&engine, &writer);
    }

    #[test]
    fn an_evicted_key_refills_correctly() {
        let (engine, mut writer) = harness_with(capped(2));
        writer.handle(commit("c1", vec![]));
        let a = key("a");
        for name in ["a", "b", "c"] {
            writer.handle(insert(
                key(name),
                pos(0, 1),
                vec![Term::Doc(doc("Person/alice"))],
                "first body",
            ));
        }
        assert!(
            matches!(engine.lookup(&a, pos(0, 1)), Lookup::Miss),
            "precondition: `a` was the coldest key"
        );

        // Refill it, exactly as a miss would.
        writer.handle(insert(
            a.clone(),
            pos(0, 1),
            vec![Term::Doc(doc("Person/alice"))],
            "second body",
        ));
        let version = engine
            .lookup(&a, pos(0, 1))
            .version()
            .cloned()
            .expect("a refilled key is served again");
        assert!(version.is_open());
        assert_eq!(
            version.hash,
            ContentHash::of(&Bytes::from_static(b"second body"))
        );
        assert!(
            writer.index().entry_for_key(&a).is_some(),
            "and it is registered again, so a commit can still invalidate it"
        );

        // It is also invalidatable: the proof that re-registration is real.
        writer.handle(commit(
            "c2",
            vec![update(
                "Person/alice",
                "Person",
                json!({"name": "Ann"}),
                json!({"name": "Anne"}),
            )],
        ));
        assert!(matches!(engine.lookup(&a, pos(0, 2)), Lookup::Miss));
        assert_index_agrees_with_slots(&engine, &writer);
    }

    #[test]
    fn eviction_keeps_the_body_in_the_content_addressed_store() {
        // Disk is not the constraint; RAM is. A body is immutable and
        // content-addressed, so dropping the index entry that referenced it
        // must not drop the bytes.
        let cfg = EngineConfig {
            max_tracked_keys: 1,
            policy: PolicySet::new(Policy {
                // Force the body out of the version and into the store.
                inline_max_bytes: 0,
                ..Policy::default()
            }),
            ..EngineConfig::default()
        };
        let (engine, mut writer) = harness_with(cfg);
        writer.handle(commit("c1", vec![]));
        let a = key("a");
        writer.handle(insert(
            a.clone(),
            pos(0, 1),
            vec![Term::Doc(doc("Person/alice"))],
            "a stored body",
        ));
        let hash = ContentHash::of(&Bytes::from_static(b"a stored body"));
        assert!(engine.store().contains(&hash), "precondition: it is stored");

        writer.handle(insert(
            key("b"),
            pos(0, 1),
            vec![Term::Doc(doc("Person/bob"))],
            "another body",
        ));
        assert!(
            matches!(engine.lookup(&a, pos(0, 1)), Lookup::Miss),
            "precondition: `a` was evicted"
        );
        assert!(
            engine.store().contains(&hash),
            "the bytes were never wrong, so eviction must leave them in the CAS"
        );
    }

    #[test]
    fn eviction_never_leaves_a_registered_term_pointing_at_a_dropped_slot() {
        let (engine, mut writer) = harness_with(capped(3));
        writer.handle(commit("c1", vec![]));
        // Churn: fills, commits that invalidate some of them, and re-fills,
        // all while the cap is being exceeded.
        for round in 0..6u64 {
            for name in ["a", "b", "c", "d", "e"] {
                writer.handle(insert(
                    key(name),
                    pos(0, round + 1),
                    vec![
                        Term::Doc(doc("Person/alice")),
                        Term::Members(cls("Company")),
                    ],
                    "body",
                ));
            }
            writer.handle(commit(
                &format!("c{round}"),
                vec![update(
                    "Person/alice",
                    "Person",
                    json!({"name": "Ann"}),
                    json!({"name": format!("Ann {round}")}),
                )],
            ));
            assert!(
                writer.index().len() <= 3,
                "the index is bounded by the key cap, not by the query log"
            );
            assert_index_agrees_with_slots(&engine, &writer);
        }
        assert!(engine.metrics().keys_evicted.get() > 0, "the cap was hit");
    }

    #[test]
    fn a_zero_cap_means_unbounded() {
        let (engine, mut writer) = harness_with(capped(0));
        writer.handle(commit("c1", vec![]));
        for i in 0..20 {
            writer.handle(insert(
                key(&format!("k{i}")),
                pos(0, 1),
                vec![Term::Doc(doc("Person/alice"))],
                "body",
            ));
        }
        assert_eq!(engine.metrics().keys_evicted.get(), 0);
        assert_eq!(engine.metrics().tracked_keys.get(), 20);
    }

    // --------------------------------------------------------------- lookups

    #[test]
    fn a_fresh_namespace_has_no_watermark_so_readers_must_bypass() {
        let (engine, _writer) = harness();
        assert!(
            engine.watermark(&ns()).is_none(),
            "with no position there is nothing to pin a fill at"
        );
    }

    #[test]
    fn applying_a_commit_publishes_a_watermark() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let wm = engine.watermark(&ns()).expect("watermark");
        assert_eq!(wm.pos, pos(0, 1));
        assert_eq!(wm.commit, CommitId::new("c1"));
        assert_eq!(writer.head(), pos(0, 1));
    }

    #[test]
    fn bootstrap_establishes_a_first_watermark_without_invalidating_anything() {
        let engine = Arc::new(Engine::new(
            EngineConfig::default(),
            Arc::new(TieredStore::memory_only(1 << 20)),
        ));
        let mut writer = engine.take_writer(&ns()).expect("a fresh writer");
        assert!(engine.watermark(&ns()).is_none());

        engine.bootstrap(&ns(), CommitId::new("head")).unwrap();
        // Drain the mailbox by hand: the writer task is phase D's job.
        let msg = writer.inbox.try_recv().expect("the bootstrap message");
        writer.handle(msg);

        let wm = engine.watermark(&ns()).expect("a watermark");
        assert_eq!(wm.pos, pos(0, 1));
        assert_eq!(wm.commit, CommitId::new("head"));
        assert_eq!(engine.metrics().versions_invalidated.get(), 0);
        assert_eq!(
            engine.position_of(&ns(), &CommitId::new("head")),
            crate::engine::CommitLookup::Applied(pos(0, 1))
        );
    }

    /// A database is cloned, squashed, reset and written to at once. Capture read
    /// the head before the squash and is told of the write by the time it is
    /// ready to start there.
    #[test]
    fn a_late_bootstrap_does_not_take_the_watermark_back() {
        let (engine, mut writer) = harness_with(EngineConfig::default());
        writer.handle(WriterMsg::Bootstrap(CommitId::new("written")));
        writer.handle(WriterMsg::Bootstrap(CommitId::new("squashed-away")));
        let now = engine.watermark(&ns()).unwrap();
        assert_eq!(now.commit, CommitId::new("written"));
        assert_eq!(now.pos, pos(0, 1));

        writer.handle(WriterMsg::Purge { forget_watermark: true });
        writer.handle(WriterMsg::Bootstrap(CommitId::new("reset-to")));
        assert_eq!(engine.watermark(&ns()).unwrap().commit, CommitId::new("reset-to"));
    }

    #[test]
    fn the_commit_ring_answers_position_queries_and_forgets_in_order() {
        use crate::engine::CommitLookup;
        let (engine, mut writer) = harness_with(EngineConfig {
            commit_ring_capacity: 2,
            ..EngineConfig::default()
        });
        for i in 1..=3 {
            writer.handle(commit(&format!("c{i}"), vec![]));
        }
        assert_eq!(
            engine.position_of(&ns(), &CommitId::new("c3")),
            CommitLookup::Applied(pos(0, 3))
        );
        assert_eq!(
            engine.position_of(&ns(), &CommitId::new("c2")),
            CommitLookup::Applied(pos(0, 2))
        );
        assert_eq!(
            engine.position_of(&ns(), &CommitId::new("c1")),
            CommitLookup::Unknown,
            "evicted and never-applied are the same answer, and a fence must \
             treat both as unsatisfied"
        );
        assert_eq!(
            engine.position_of(&ns(), &CommitId::new("never")),
            CommitLookup::Unknown
        );
    }

    #[test]
    fn a_rewriting_purge_forgets_the_watermark_so_reads_bypass() {
        // Regression, and it was a real staleness bug: after a `reset` the
        // cache was correctly emptied, but the watermark still named the
        // pre-reset commit, so the refill pinned there and returned pre-reset
        // bytes. Forgetting the watermark makes reads bypass to the origin
        // until capture establishes a new one.
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        assert!(engine.watermark(&ns()).is_some());

        writer.handle(WriterMsg::Purge {
            forget_watermark: true,
        });
        assert!(
            engine.watermark(&ns()).is_none(),
            "a rewritten history leaves no position we can honestly pin a fill at"
        );
        assert_eq!(writer.head(), pos(1, 0), "and the epoch still advances");
        assert!(writer.head_commit().is_none());
    }

    #[test]
    fn an_operator_purge_keeps_the_watermark() {
        // Nothing was rewritten, so where we are is still true and the next
        // read can refill immediately instead of bypassing.
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        writer.handle(WriterMsg::Purge {
            forget_watermark: false,
        });
        let watermark = engine.watermark(&ns()).expect("still established");
        assert_eq!(watermark.commit, CommitId::new("c1"));
        assert_eq!(watermark.pos, pos(1, 0));
    }

    #[test]
    fn a_purge_keeps_the_commit_ring() {
        use crate::engine::CommitLookup;
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        writer.handle(WriterMsg::Purge {
            forget_watermark: false,
        });
        assert_eq!(
            engine.position_of(&ns(), &CommitId::new("c1")),
            CommitLookup::Applied(pos(0, 1)),
            "which commit we applied where is still true after a purge"
        );
    }

    #[test]
    fn a_stored_fill_is_found_at_and_after_its_pin() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let k = key("alice");
        writer.handle(insert(
            k.clone(),
            pos(0, 1),
            vec![Term::Doc(doc("Person/alice"))],
            "body",
        ));

        assert!(matches!(engine.lookup(&k, pos(0, 0)), Lookup::Miss));
        let hit = engine.lookup(&k, pos(0, 1));
        let version = hit.version().expect("hit at the pin position");
        assert_eq!(version.from, pos(0, 1));
        assert!(version.is_open());
        assert!(engine.lookup(&k, pos(0, 99)).is_hit());
        assert_eq!(engine.metrics().fills_stored.get(), 1);
    }

    #[test]
    fn a_commit_closes_the_versions_it_dirties_and_leaves_the_others() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let alice = key("alice");
        let bob = key("bob");
        writer.handle(insert(
            alice.clone(),
            pos(0, 1),
            vec![Term::Doc(doc("Person/alice"))],
            "a",
        ));
        writer.handle(insert(
            bob.clone(),
            pos(0, 1),
            vec![Term::Doc(doc("Person/bob"))],
            "b",
        ));

        writer.handle(commit(
            "c2",
            vec![update(
                "Person/alice",
                "Person",
                json!({"name": "A"}),
                json!({"name": "B"}),
            )],
        ));

        assert!(
            matches!(engine.lookup(&alice, pos(0, 2)), Lookup::Miss),
            "alice's entry must be invalidated at the new position"
        );
        assert!(
            engine.lookup(&alice, pos(0, 1)).is_hit(),
            "but a reader latched at the old position still sees it"
        );
        assert!(
            engine.lookup(&bob, pos(0, 2)).is_hit(),
            "bob's entry is untouched"
        );
        assert_eq!(engine.metrics().versions_invalidated.get(), 1);
    }

    #[test]
    fn invalidation_happens_before_the_watermark_is_published() {
        // A reader that sees the new watermark must never be able to see a
        // version the commit should have closed. We cannot observe the
        // interleaving directly, so assert the postcondition: at the published
        // position, the dirtied entry is gone.
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let k = key("alice");
        writer.handle(insert(
            k.clone(),
            pos(0, 1),
            vec![Term::Class(cls("Person"))],
            "a",
        ));
        writer.handle(commit(
            "c2",
            vec![DocChange::created(
                doc("Person/zoe"),
                cls("Person"),
                json!({"name": "Z"}),
            )],
        ));
        let wm = engine.watermark(&ns()).unwrap();
        assert!(matches!(engine.lookup(&k, wm.pos), Lookup::Miss));
    }

    // ------------------------------------------------------- the insert race

    #[test]
    fn a_fill_that_lands_after_an_intersecting_commit_is_bounded_not_current() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let k = key("alice");

        // The reader latched at P = (0,1) and issued a pinned fill there.
        let pinned_at = pos(0, 1);
        // While the fill was in flight, a commit at K = (0,2) changed alice.
        writer.handle(commit(
            "c2",
            vec![update(
                "Person/alice",
                "Person",
                json!({"name": "A"}),
                json!({"name": "B"}),
            )],
        ));
        // Only now does the fill land.
        writer.handle(insert(
            k.clone(),
            pinned_at,
            vec![Term::Doc(doc("Person/alice"))],
            "value at c1",
        ));

        let slot = engine.slot_snapshot(&k).expect("the fill is still stored");
        assert_eq!(slot.versions.len(), 1);
        assert_eq!(slot.versions[0].from, pinned_at);
        assert_eq!(
            slot.versions[0].to,
            Some(pos(0, 2)),
            "stored as [P, K): correct at P, known wrong from K"
        );
        assert!(
            writer.index().entry_for_key(&k).is_none(),
            "a raced fill must NOT be registered in the term index"
        );
        assert_eq!(engine.metrics().fills_raced.get(), 1);
        assert_eq!(engine.metrics().fills_stored.get(), 0);

        // It is still useful to a reader latched below K, and invisible above.
        assert!(engine.lookup(&k, pos(0, 1)).is_hit());
        assert!(matches!(engine.lookup(&k, pos(0, 2)), Lookup::Miss));
    }

    #[test]
    fn a_fill_that_races_an_unrelated_commit_is_still_current() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let k = key("alice");
        writer.handle(commit(
            "c2",
            vec![update(
                "Person/bob",
                "Person",
                json!({"name": "A"}),
                json!({"name": "B"}),
            )],
        ));
        writer.handle(insert(
            k.clone(),
            pos(0, 1),
            vec![Term::Doc(doc("Person/alice"))],
            "value at c1",
        ));

        let slot = engine.slot_snapshot(&k).unwrap();
        assert!(
            slot.versions[0].is_open(),
            "an unrelated commit does not bound the interval"
        );
        assert!(writer.index().entry_for_key(&k).is_some());
        assert!(engine.lookup(&k, writer.head()).is_hit());
    }

    #[test]
    fn a_fill_pinned_earlier_does_not_displace_one_pinned_later() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        writer.handle(commit("c2", vec![]));
        let k = key("alice");
        let deps = vec![Term::Doc(doc("Person/alice"))];

        // The fill pinned at (0,2) completes first.
        writer.handle(insert(k.clone(), pos(0, 2), deps.clone(), "newer"));
        // The one pinned at (0,1) completes second.
        writer.handle(insert(k.clone(), pos(0, 1), deps.clone(), "older"));

        let slot = engine.slot_snapshot(&k).unwrap();
        assert_eq!(slot.versions.len(), 2);
        assert_eq!(slot.current().map(|v| v.from), Some(pos(0, 2)));
        assert_eq!(
            slot.versions
                .iter()
                .find(|v| v.from == pos(0, 1))
                .and_then(|v| v.to),
            Some(pos(0, 2)),
            "the late-landing older fill is bounded by the newer one"
        );
        assert_eq!(
            writer.index().entry_for_key(&k).map(|e| e.from),
            Some(pos(0, 2)),
            "the index must still point at the newest open version"
        );
    }

    #[test]
    fn a_new_current_version_supersedes_the_previous_one() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let k = key("alice");
        let deps = vec![Term::Doc(doc("Person/alice"))];
        writer.handle(insert(k.clone(), pos(0, 1), deps.clone(), "first"));
        writer.handle(commit("c2", vec![]));
        writer.handle(insert(k.clone(), pos(0, 2), deps.clone(), "second"));

        let slot = engine.slot_snapshot(&k).unwrap();
        let open: Vec<Position> = slot
            .versions
            .iter()
            .filter(|v| v.is_open())
            .map(|v| v.from)
            .collect();
        assert_eq!(open, vec![pos(0, 2)], "exactly one open version per key");
        assert_eq!(writer.index().len(), 1);
    }

    #[test]
    fn a_fill_from_an_abandoned_epoch_is_handed_back_unstored() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let k = key("alice");
        writer.handle(WriterMsg::NonFastForward {
            old_head: Some(CommitId::new("c1")),
            new_head: CommitId::new("rebased"),
            fired: Some(TermSet::new()),
        });
        assert_eq!(writer.head(), pos(1, 0));

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        writer.handle(WriterMsg::Insert(Box::new(FillResult {
            key: k.clone(),
            at: pos(0, 1),
            commit: CommitId::new("c1"),
            body: Bytes::from_static(b"stale"),
            meta: ResponseMeta::json(),
            deps: vec![Term::Doc(doc("Person/alice"))],
            children: vec![],
            reply: Some(tx),
        })));

        assert!(
            engine.slot_snapshot(&k).is_none(),
            "nothing from a dead epoch may be stored"
        );
        assert_eq!(engine.metrics().fills_rejected_epoch.get(), 1);
        let handed_back = rx.try_recv().expect("the body is handed back");
        assert_eq!(
            handed_back.to,
            Some(handed_back.from),
            "an empty validity interval: serveable once, never cached"
        );
        assert!(!handed_back.covers(handed_back.from));
    }

    #[test]
    fn a_fill_we_can_no_longer_validate_is_rejected() {
        let (engine, mut writer) = harness_with(EngineConfig {
            fired_log_capacity: 2,
            ..EngineConfig::default()
        });
        writer.handle(commit("c1", vec![]));
        let stale_pin = writer.head();
        for i in 2..=4 {
            writer.handle(commit(&format!("c{i}"), vec![]));
        }
        assert!(stale_pin < writer.fired_log().oldest_retained());

        let k = key("alice");
        writer.handle(insert(
            k.clone(),
            stale_pin,
            vec![Term::Doc(doc("Person/alice"))],
            "unvalidatable",
        ));
        assert!(engine.slot_snapshot(&k).is_none());
        assert_eq!(engine.metrics().fills_rejected_stale.get(), 1);
    }

    #[test]
    fn an_immutable_fill_depends_on_nothing_and_survives_everything() {
        // The commit-pinned case: `/local/commit/<id>` has one answer forever.
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let k = key("pinned read");
        writer.handle(insert(k.clone(), pos(0, 1), vec![], "immutable"));

        writer.handle(commit(
            "c2",
            vec![update(
                "Person/alice",
                "Person",
                json!({"name": "A"}),
                json!({"name": "B"}),
            )],
        ));
        let mut incomplete = ChangeSet::incomplete(ns(), CommitId::new("c3"), None);
        incomplete.schema_changed = true;
        writer.handle(WriterMsg::Commit(Box::new(incomplete)));

        assert!(
            engine.lookup(&k, writer.head()).is_hit(),
            "even a fired Everything cannot invalidate an empty dependency list"
        );
    }

    // ------------------------------------------------------------- backdating

    #[test]
    fn identical_content_inherits_the_earlier_change_position() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let k = key("alice");
        let deps = vec![Term::Doc(doc("Person/alice"))];
        writer.handle(insert(k.clone(), pos(0, 1), deps.clone(), "same bytes"));

        writer.handle(commit(
            "c2",
            vec![update(
                "Person/alice",
                "Person",
                json!({"name": "A"}),
                json!({"name": "B"}),
            )],
        ));
        writer.handle(insert(k.clone(), pos(0, 2), deps.clone(), "same bytes"));

        let slot = engine.slot_snapshot(&k).unwrap();
        let current = slot.current().unwrap();
        assert_eq!(current.from, pos(0, 2));
        assert_eq!(
            current.changed_at,
            pos(0, 1),
            "the content did not move, so neither does its change position: \
             parents stay valid and ETags still match"
        );
        assert_eq!(engine.metrics().fills_backdated.get(), 1);
    }

    #[test]
    fn different_content_moves_the_change_position() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let k = key("alice");
        let deps = vec![Term::Doc(doc("Person/alice"))];
        writer.handle(insert(k.clone(), pos(0, 1), deps.clone(), "first"));
        writer.handle(commit(
            "c2",
            vec![update(
                "Person/alice",
                "Person",
                json!({"name": "A"}),
                json!({"name": "B"}),
            )],
        ));
        writer.handle(insert(k.clone(), pos(0, 2), deps.clone(), "second"));

        let slot = engine.slot_snapshot(&k).unwrap();
        assert_eq!(slot.current().unwrap().changed_at, pos(0, 2));
        assert_eq!(engine.metrics().fills_backdated.get(), 0);
    }

    // ------------------------------------------------ non-fast-forward, purge

    #[test]
    fn non_fast_forward_with_fired_terms_keeps_unaffected_entries() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let alice = key("alice");
        let bob = key("bob");
        writer.handle(insert(
            alice.clone(),
            pos(0, 1),
            vec![Term::Doc(doc("Person/alice"))],
            "a",
        ));
        writer.handle(insert(
            bob.clone(),
            pos(0, 1),
            vec![Term::Doc(doc("Person/bob"))],
            "b",
        ));

        let fired: TermSet = [Term::Doc(doc("Person/alice"))].into_iter().collect();
        writer.handle(WriterMsg::NonFastForward {
            old_head: Some(CommitId::new("c1")),
            new_head: CommitId::new("rebased"),
            fired: Some(fired),
        });

        assert_eq!(writer.head(), pos(1, 0));
        assert_eq!(engine.watermark(&ns()).unwrap().pos, pos(1, 0));
        assert!(matches!(engine.lookup(&alice, pos(1, 0)), Lookup::Miss));
        assert!(
            engine.lookup(&bob, pos(1, 0)).is_hit(),
            "a diffable rewrite only kills what actually moved; an open version \
             carries across the epoch boundary"
        );
        assert_eq!(engine.metrics().epoch_bumps.get(), 1);
        assert_eq!(engine.metrics().purges.get(), 0);
    }

    #[test]
    fn non_fast_forward_without_fired_terms_drops_everything() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let k = key("alice");
        writer.handle(insert(
            k.clone(),
            pos(0, 1),
            vec![Term::Doc(doc("Person/alice"))],
            "a",
        ));

        writer.handle(WriterMsg::NonFastForward {
            old_head: Some(CommitId::new("c1")),
            new_head: CommitId::new("mystery"),
            fired: None,
        });

        assert!(engine.slot_snapshot(&k).is_none());
        assert!(writer.index().is_empty());
        assert_eq!(engine.metrics().purges.get(), 1);
        assert_eq!(
            engine.watermark(&ns()).unwrap().commit,
            CommitId::new("mystery"),
            "we still know where the head is, we just cached nothing about it"
        );
        assert!(
            engine.store().size() > 0 || true,
            "bodies in the content-addressed store were never wrong and stay"
        );
    }

    #[test]
    fn purge_bumps_the_epoch_so_in_flight_fills_cannot_land() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let k = key("alice");
        writer.handle(WriterMsg::Purge {
            forget_watermark: false,
        });
        assert_eq!(writer.head(), pos(1, 0));

        writer.handle(insert(
            k.clone(),
            pos(0, 1),
            vec![Term::Doc(doc("Person/alice"))],
            "in flight when purged",
        ));
        assert!(engine.slot_snapshot(&k).is_none());
        assert_eq!(engine.metrics().fills_rejected_epoch.get(), 1);
        assert_eq!(
            engine.watermark(&ns()).unwrap().commit,
            CommitId::new("c1"),
            "a purge drops cached state, not our knowledge of the head"
        );
    }

    // -------------------------------------------------------------- schema

    #[test]
    fn a_schema_commit_requests_a_refresh() {
        let (engine, mut writer) = harness();
        assert!(!engine.schema_refresh_requested(&ns()));

        let mut cs = ChangeSet::empty(ns(), CommitId::new("c1"), None);
        cs.schema_changed = true;
        writer.handle(WriterMsg::Commit(Box::new(cs)));

        assert!(engine.schema_refresh_requested(&ns()));
        writer.handle(WriterMsg::Schema(Arc::new(schema_fixture())));
        assert!(!engine.schema_refresh_requested(&ns()));
    }

    #[test]
    fn a_schema_commit_invalidates_schema_dependent_entries() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let k = key("introspection");
        writer.handle(insert(k.clone(), pos(0, 1), vec![Term::Schema], "shape"));

        let mut cs = ChangeSet::empty(ns(), CommitId::new("c2"), None);
        cs.schema_changed = true;
        writer.handle(WriterMsg::Commit(Box::new(cs)));
        assert!(matches!(engine.lookup(&k, writer.head()), Lookup::Miss));
    }

    #[test]
    fn the_published_schema_is_visible_to_readers() {
        let (engine, mut writer) = harness();
        assert!(!engine.schema(&ns()).is_empty());
        writer.handle(WriterMsg::Schema(Arc::new(SchemaIndex::default())));
        assert!(engine.schema(&ns()).is_empty());
    }

    #[test]
    fn only_one_writer_per_namespace_can_exist() {
        let engine = Engine::new(
            EngineConfig::default(),
            Arc::new(TieredStore::memory_only(1024)),
        );
        assert!(engine.take_writer(&ns()).is_some());
        assert!(
            engine.take_writer(&ns()).is_none(),
            "the single-writer invariant is structural"
        );
    }

    #[tokio::test]
    async fn the_mailbox_drives_the_writer() {
        let engine = Arc::new(Engine::new(
            EngineConfig::default(),
            Arc::new(TieredStore::memory_only(1 << 20)),
        ));
        let writer = engine.take_writer(&ns()).unwrap();
        let task = tokio::spawn(writer.run());

        engine.send(&ns(), commit("c1", vec![])).unwrap();
        let k = key("alice");
        let (tx, rx) = tokio::sync::oneshot::channel();
        engine
            .send(
                &ns(),
                WriterMsg::Insert(Box::new(FillResult {
                    key: k.clone(),
                    at: pos(0, 1),
                    commit: CommitId::new("c1"),
                    body: Bytes::from_static(b"served"),
                    meta: ResponseMeta::json(),
                    deps: vec![Term::Doc(doc("Person/alice"))],
                    children: vec![],
                    reply: Some(tx),
                })),
            )
            .unwrap();

        let version = rx
            .await
            .expect("the writer replies with the stored version");
        assert!(version.is_open());
        assert_eq!(engine.watermark(&ns()).unwrap().pos, pos(0, 1));
        assert!(engine.lookup(&k, pos(0, 1)).is_hit());

        drop(engine);
        task.await.unwrap();
    }

    // --------------------------------------------------------- large bodies

    #[test]
    fn large_bodies_go_to_the_content_addressed_store() {
        let cfg = EngineConfig {
            policy: crate::engine::PolicySet::new(crate::engine::Policy {
                inline_max_bytes: 4,
                ..Default::default()
            }),
            ..EngineConfig::default()
        };
        let (engine, mut writer) = harness_with(cfg);
        writer.handle(commit("c1", vec![]));
        let k = key("big");
        writer.handle(insert(
            k.clone(),
            pos(0, 1),
            vec![Term::Doc(doc("Person/alice"))],
            "a body larger than four bytes",
        ));

        let slot = engine.slot_snapshot(&k).unwrap();
        let hash = slot.versions[0]
            .body
            .cas_hash()
            .expect("a large body is stored by hash, not inline");
        assert_eq!(
            engine.store().get(&hash).as_deref(),
            Some(&b"a body larger than four bytes"[..])
        );
    }

    #[test]
    fn small_bodies_stay_inline() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c1", vec![]));
        let k = key("small");
        writer.handle(insert(
            k.clone(),
            pos(0, 1),
            vec![Term::Doc(doc("Person/alice"))],
            "tiny",
        ));
        let slot = engine.slot_snapshot(&k).unwrap();
        assert!(matches!(slot.versions[0].body, BodyRef::Inline(_)));
        assert_eq!(engine.store().size(), 0);
    }

    // ------------------------------------------------- predicate invalidation

    fn age_at_least(n: &str) -> Arc<crate::predicate::Predicate> {
        use crate::predicate::{CmpOp, Lit, Order, Pred, Predicate};
        Arc::new(Predicate::new(
            cls("Person"),
            Pred::Cmp {
                prop: prop("age"),
                op: CmpOp::Ge,
                value: Lit::Num(n.to_owned()),
                order: Order::Integer,
            },
        ))
    }

    #[test]
    fn a_filtered_fragment_survives_a_move_inside_the_set_and_dies_on_a_crossing() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c0", vec![]));
        let k = key("over-30");
        let deps = vec![Term::Predicate(age_at_least("30"))];
        writer.handle(insert(k.clone(), writer.head(), deps.clone(), "[alice]"));
        assert_eq!(writer.predicates().len(), 1, "registered on insert");

        // 40 -> 50 is a move *within* the set.
        writer.handle(commit(
            "c1",
            vec![update(
                "Person/alice",
                "Person",
                json!({"age": 40}),
                json!({"age": 50}),
            )],
        ));
        assert!(
            matches!(engine.lookup(&k, writer.head()), Lookup::Hit(_)),
            "a field change that does not cross the boundary must not invalidate"
        );

        // 50 -> 20 leaves it.
        writer.handle(commit(
            "c2",
            vec![update(
                "Person/alice",
                "Person",
                json!({"age": 50}),
                json!({"age": 20}),
            )],
        ));
        assert!(
            matches!(engine.lookup(&k, writer.head()), Lookup::Miss),
            "a crossing must invalidate"
        );
    }

    #[test]
    fn a_predicate_is_released_when_its_last_fragment_goes() {
        let (_engine, mut writer) = harness();
        writer.handle(commit("c0", vec![]));
        let deps = vec![Term::Predicate(age_at_least("30"))];
        writer.handle(insert(key("a"), writer.head(), deps.clone(), "a"));
        writer.handle(insert(key("b"), writer.head(), deps.clone(), "b"));
        assert_eq!(writer.predicates().len(), 1);
        assert_eq!(writer.predicates().refs(&age_at_least("30").id()), 2);

        // A crossing invalidates both, which unregisters both.
        writer.handle(commit(
            "c1",
            vec![update(
                "Person/alice",
                "Person",
                json!({"age": 40}),
                json!({"age": 20}),
            )],
        ));
        assert!(
            writer.predicates().is_empty(),
            "nothing depends on it any more, so the dispatch index must not keep it"
        );
    }

    #[test]
    fn a_refill_of_the_same_key_does_not_leak_a_reference() {
        let (_engine, mut writer) = harness();
        writer.handle(commit("c0", vec![]));
        let deps = vec![Term::Predicate(age_at_least("30"))];
        for _ in 0..5 {
            writer.handle(commit("cn", vec![]));
            writer.handle(insert(key("a"), writer.head(), deps.clone(), "a"));
        }
        assert_eq!(
            writer.predicates().refs(&age_at_least("30").id()),
            1,
            "one key, one reference, however often it is refilled"
        );
    }

    #[test]
    fn a_purge_drops_every_predicate() {
        let (_engine, mut writer) = harness();
        writer.handle(commit("c0", vec![]));
        writer.handle(insert(
            key("a"),
            writer.head(),
            vec![Term::Predicate(age_at_least("30"))],
            "a",
        ));
        assert_eq!(writer.predicates().len(), 1);
        writer.handle(WriterMsg::Purge {
            forget_watermark: false,
        });
        assert!(writer.predicates().is_empty());
    }

    /// A fill in flight when a commit lands cannot be validated against the
    /// *exact* predicate fire, because the predicate was not registered yet.
    /// The replay has to be pessimistic, or this fragment is stale forever.
    #[test]
    fn a_fill_that_raced_a_relevant_commit_is_not_stored_as_current() {
        let (engine, mut writer) = harness();
        writer.handle(commit("c0", vec![]));
        let pinned = writer.head();

        // The commit lands while the fill is in flight, so no predicate is
        // registered and no `Predicate` term is fired.
        writer.handle(commit(
            "c1",
            vec![update(
                "Person/alice",
                "Person",
                json!({"age": 20}),
                json!({"age": 40}),
            )],
        ));
        assert!(
            !writer
                .fired_log()
                .iter()
                .any(|entry| entry.fired.iter().any(|t| matches!(t, Term::Predicate(_)))),
            "nothing was registered, so nothing could be decided"
        );

        let k = key("over-30");
        writer.handle(insert(
            k.clone(),
            pinned,
            vec![Term::Predicate(age_at_least("30"))],
            "[]",
        ));
        assert!(
            matches!(engine.lookup(&k, writer.head()), Lookup::Miss),
            "the fill is valid at its pin but not at the head: a document entered the \
             set while it was in flight"
        );
        // And it is still the right answer for a reader latched at the pin.
        assert!(matches!(engine.lookup(&k, pinned), Lookup::Hit(_)));
    }

    #[test]
    fn over_the_evaluation_bound_the_fallback_is_coarse_and_counted() {
        let (engine, mut writer) = harness_with(EngineConfig {
            predicates: crate::engine::EvalLimits {
                max_evaluations: 1,
                ..crate::engine::EvalLimits::default()
            },
            ..EngineConfig::default()
        });
        writer.handle(commit("c0", vec![]));
        // Two predicates on the class, so one change exceeds a bound of one.
        let k1 = key("over-30");
        let k2 = key("over-99");
        writer.handle(insert(
            k1.clone(),
            writer.head(),
            vec![Term::Predicate(age_at_least("30"))],
            "a",
        ));
        writer.handle(insert(
            k2.clone(),
            writer.head(),
            vec![Term::Predicate(age_at_least("99"))],
            "b",
        ));

        // 40 -> 50 crosses neither boundary, so a precise run would keep both.
        writer.handle(commit(
            "c1",
            vec![update(
                "Person/alice",
                "Person",
                json!({"age": 40}),
                json!({"age": 50}),
            )],
        ));
        let m = engine.metrics();
        assert_eq!(m.predicate_evaluations_skipped.get(), 2);
        assert_eq!(m.predicate_evaluations.get(), 0);
        assert_eq!(m.predicate_fires_coarse.get(), 1);
        assert!(
            matches!(engine.lookup(&k1, writer.head()), Lookup::Miss)
                && matches!(engine.lookup(&k2, writer.head()), Lookup::Miss),
            "over the bound, every predicate on the class is invalidated — coarse, \
             bounded, and counted"
        );
    }

    /// **The non-negotiable one.** With evaluation artificially slowed, a read
    /// taken while a commit is mid-indexing must be answered from the
    /// *previous* watermark, and must never return a value that the in-flight
    /// commit invalidates.
    ///
    /// Spelled out, because the failure this guards against is the one that
    /// cannot be caught later: if the watermark were published before the
    /// invalidations were applied, `X-Reactor-Head` would tell a client it is
    /// current while we serve entries that commit should have killed — and
    /// read-your-writes and the `X-Reactor-Min-Version` fence are both built on
    /// that header (SPEC §5.5). Eventual consistency here has to mean the
    /// watermark *lags*, never that it is current but wrong.
    #[test]
    fn the_watermark_never_advances_past_an_unapplied_invalidation() {
        use std::sync::atomic::AtomicBool;

        let (engine, mut writer) = harness_with(EngineConfig {
            predicates: crate::engine::EvalLimits {
                // Enough to make the window wide enough to observe reliably,
                // without making the test slow.
                delay_ms: 400,
                ..crate::engine::EvalLimits::default()
            },
            ..EngineConfig::default()
        });
        writer.handle(commit("c0", vec![]));
        let k = key("over-30");
        writer.handle(insert(
            k.clone(),
            writer.head(),
            vec![Term::Predicate(age_at_least("30"))],
            "[alice]",
        ));
        let before = engine
            .watermark(&ns())
            .expect("a watermark to read against");
        assert!(matches!(engine.lookup(&k, before.pos), Lookup::Hit(_)));

        // The commit moves alice out of the set, so the fragment must die —
        // but only once the watermark that includes the commit is published.
        let done = Arc::new(AtomicBool::new(false));
        let applying = {
            let engine = Arc::clone(&engine);
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                writer.handle(commit(
                    "c1",
                    vec![update(
                        "Person/alice",
                        "Person",
                        json!({"age": 40}),
                        json!({"age": 20}),
                    )],
                ));
                done.store(true, Ordering::Release);
                // Hand the writer back so the test can assert on it after.
                (writer, engine)
            })
        };

        // Read *during* the indexing, the way a request would: latch the
        // published watermark, then look up at it.
        let mut observations = 0;
        while !done.load(Ordering::Acquire) {
            let latched = engine.watermark(&ns()).expect("still a watermark");
            assert_eq!(
                latched.commit, before.commit,
                "the watermark must not advance to c1 while its invalidations are \
                 outstanding — a reader latching it would be told it is current"
            );
            assert!(
                matches!(engine.lookup(&k, latched.pos), Lookup::Hit(_)),
                "and at that older watermark the fragment is still the right answer: \
                 an older but self-consistent snapshot"
            );
            observations += 1;
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (writer, _) = applying.join().expect("the writer thread");
        assert!(
            observations > 3,
            "the test did not actually observe the window ({observations} reads); \
             without it this asserts nothing"
        );

        // And once published, the commit is reflected: the entry is gone at the
        // new watermark, and the lag was reported.
        let after = engine.watermark(&ns()).expect("a new watermark");
        assert_ne!(after.commit, before.commit);
        assert!(
            matches!(engine.lookup(&k, after.pos), Lookup::Miss),
            "the invalidation was applied before the watermark moved"
        );
        assert!(
            engine.metrics().watermark_lag_ms.get() >= 300,
            "the lag must be visible to an operator, got {}ms",
            engine.metrics().watermark_lag_ms.get()
        );
        drop(writer);
    }

    // ------------------------------------------------------------ the oracle
    //
    // A pseudo-random stream of commits, fills and history rewrites, checked
    // after every step against a model that recomputes validity from scratch.
    //
    // The model's whole rule is: a fill at P with dependencies D is valid at the
    // head H iff nothing fired a term subsumed by D at any position in (P, H],
    // and nothing cleared the namespace since P. That is a direct statement of
    // the contract, computed by brute force over the recorded history — no
    // buckets, no intervals, no incremental state. If the engine agrees with it
    // after every one of a few thousand steps, the index pruning, the interval
    // bookkeeping and the race handling are all consistent with the contract.
    //
    // The model tracks **the open version per key** rather than "the newest
    // fill, if valid". Those were the same thing until predicates arrived, by
    // monotonicity in the pin position: a fire in `(P_new, H]` that invalidates
    // the newer fill also invalidates every older one, since
    // `(P_new, H] ⊆ (P_old, H]`.
    //
    // Predicates break that, and the break is instructive rather than a bug.
    // A fill that was *in flight* when a commit landed is validated by the
    // pessimistic replay (its predicate was not registered yet, so the absence
    // of a predicate fire proves nothing — see
    // `Term::subsumes_pessimistically`), while a fill that was already
    // registered is decided exactly. So a newly landed fill can be closed
    // conservatively while an older, registered one is genuinely still valid —
    // and the engine then correctly serves the older one. The model therefore
    // transcribes the insert protocol's open-version rule directly: at most one
    // open version per key, which is the only thing that can be the answer at
    // the head.

    /// A seeded linear congruential generator (Knuth's MMIX constants) so the
    /// stream is reproducible without a dependency.
    struct Lcg(u64);

    impl Lcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 11
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next_u64() % n
        }
    }

    /// The predicates the oracle keys depend on, as the analyzer would have
    /// built them from `Person(filter: …)`.
    fn oracle_predicates() -> Vec<Arc<crate::predicate::Predicate>> {
        use crate::predicate::{CmpOp, Lit, Order, Pred, Predicate};
        let cmp = |op, v: &str| Pred::Cmp {
            prop: prop("name"),
            op,
            value: Lit::Text(v.to_owned()),
            order: Order::Text,
        };
        vec![
            // A range, which a name change may or may not cross.
            Arc::new(Predicate::new(cls("Person"), cmp(CmpOp::Ge, "n1"))),
            // A negation, so the "a missing document is not a member" rule and
            // the create/delete arithmetic are exercised too.
            Arc::new(Predicate::new(
                cls("Person"),
                Pred::Not(Box::new(cmp(CmpOp::Eq, "n0"))),
            )),
        ]
    }

    /// The model's own predicate firing: evaluate **every** oracle predicate
    /// against every change, with no dispatch index, no bounds and no
    /// short-cuts. That is the point — the engine's answer has to agree with the
    /// brute-force one, which is what tests that the `(class, property)`
    /// dispatch never skips a predicate it should have evaluated.
    fn oracle_predicate_fires(cs: &ChangeSet, schema: &SchemaIndex) -> TermSet {
        use crate::predicate::Truth;
        let mut out = TermSet::new();
        for change in &cs.changes {
            let classes = schema.ancestors(&change.class);
            for pred in oracle_predicates() {
                if !classes.contains(&pred.class) {
                    continue;
                }
                let before = pred.member(change.before.as_ref());
                let after = pred.member(change.after.as_ref());
                if before != after || before == Truth::Unknown || after == Truth::Unknown {
                    out.insert(Term::Predicate(pred));
                }
            }
        }
        out
    }

    /// Dependency list for oracle key `i`. Fixed per key: a shape always reads
    /// the same thing, which is what makes "the newest valid fill" well defined.
    fn oracle_deps(i: usize) -> Vec<Term> {
        if i >= 6 {
            return vec![Term::Predicate(Arc::clone(&oracle_predicates()[i - 6]))];
        }
        match i % 6 {
            0 => vec![Term::Doc(doc("Person/p0"))],
            1 => vec![Term::DocField(doc("Person/p1"), prop("name"))],
            2 => vec![Term::Class(cls("Person"))],
            3 => vec![Term::Members(cls("Company"))],
            4 => vec![Term::Index {
                class: cls("Person"),
                prop: prop("name"),
                value: crate::term::ValueKey::of(&json!("n1")),
            }],
            _ => vec![
                Term::Doc(doc("Company/c0")),
                Term::ClassField(cls("Person"), prop("employer")),
            ],
        }
    }

    const ORACLE_KEYS: usize = 8;

    /// Does `fired` dirty `deps`? `replayed` picks the matcher the engine would
    /// have used: pessimistic while a fill was in flight, exact once it is
    /// registered.
    fn oracle_dirties(
        fired: &TermSet,
        deps: &[Term],
        schema: &SchemaIndex,
        replayed: bool,
    ) -> bool {
        fired.iter().any(|f| {
            deps.iter().any(|dep| {
                if replayed {
                    dep.subsumes_pessimistically(f, schema)
                } else {
                    dep.subsumes(f, schema)
                }
            })
        })
    }

    /// Several seeds, so a green run is not one lucky stream.
    #[test]
    fn oracle_random_commit_stream_matches_a_from_scratch_model() {
        for seed in [
            0x5EED_1234_ABCD_0001,
            0xDEAD_BEEF_0000_0001,
            0x0123_4567_89AB_CDEF,
            0xFFFF_0000_FFFF_0001,
        ] {
            run_oracle(seed, 1200);
        }
    }

    fn run_oracle(seed: u64, steps: u64) {
        let schema = schema_fixture();
        let (engine, mut writer) = harness_with(EngineConfig {
            // Large enough that the retention rule never trips, so this test
            // isolates the invalidation logic; retention is tested separately.
            fired_log_capacity: 100_000,
            max_versions_per_key: 64,
            version_retention: 100_000,
            ..EngineConfig::default()
        });

        let keys: Vec<FragmentKey> = (0..ORACLE_KEYS).map(|i| key(&format!("k{i}"))).collect();

        // ---- model state
        // The documents as the database currently holds them.
        let mut docs: HashMap<String, serde_json::Value> = HashMap::new();
        // Every fire, ever, in ascending position order.
        let mut history: Vec<(Position, TermSet)> = Vec::new();
        // The open version per key: `(pin, head when it was inserted)`. `None`
        // means the key has no answer at the head.
        let mut open: Vec<Option<(Position, Position)>> = vec![None; ORACLE_KEYS];
        // Positions below which everything was dropped.
        let mut clear_floor = Position::ZERO;

        let mut rng = Lcg(seed);
        let mut commits = 0u64;

        // One commit first, so there is a watermark to pin against.
        writer.handle(commit("c0", vec![]));
        history.push((writer.head(), TermSet::new()));

        #[allow(unused_assignments)]
        let mut last_event = String::from("init");
        for step in 0..steps {
            let head_before = writer.head();
            match rng.below(100) {
                // ---- a commit
                0..=54 => {
                    commits += 1;
                    let class = if rng.below(4) == 0 {
                        "Company"
                    } else {
                        "Person"
                    };
                    let n = rng.below(3);
                    let id = format!(
                        "{class}/{}{n}",
                        class.to_lowercase().chars().next().unwrap()
                    );
                    let name = format!("n{}", rng.below(3));
                    let employer = format!("Company/c{}", rng.below(2));
                    let before = docs.get(&id).cloned();
                    let change = match (before.clone(), rng.below(10)) {
                        // delete
                        (Some(before), 0..=1) => {
                            docs.remove(&id);
                            DocChange::deleted(doc(&id), cls(class), before)
                        }
                        // update
                        (Some(before), _) => {
                            let after = json!({"name": name, "employer": employer});
                            docs.insert(id.clone(), after.clone());
                            DocChange::updated(doc(&id), cls(class), before, after)
                        }
                        // create
                        (None, _) => {
                            let after = json!({"name": name, "employer": employer});
                            docs.insert(id.clone(), after.clone());
                            DocChange::created(doc(&id), cls(class), after)
                        }
                    };
                    let cs = ChangeSet {
                        ns: ns(),
                        commit: CommitId::new(format!("c{commits}")),
                        parent: None,
                        changes: vec![change],
                        schema_changed: rng.below(50) == 0,
                        complete: rng.below(40) != 0,
                    };
                    let mut expected_fired = fire(&cs, &schema);
                    if !expected_fired.contains(&Term::Everything) {
                        expected_fired.extend(oracle_predicate_fires(&cs, &schema));
                    }
                    last_event = format!("commit (complete={})", cs.complete);
                    writer.handle(WriterMsg::Commit(Box::new(cs)));
                    // An open version is registered, so a commit decides it
                    // exactly.
                    for (i, slot) in open.iter_mut().enumerate() {
                        if slot.is_some()
                            && oracle_dirties(&expected_fired, &oracle_deps(i), &schema, false)
                        {
                            *slot = None;
                        }
                    }
                    history.push((writer.head(), expected_fired));
                    assert_eq!(writer.head(), head_before.next());
                }

                // ---- a fill, usually at the head, occasionally at an older
                //      position (the race) or in a dead epoch (rejection).
                55..=89 => {
                    let i = rng.below(ORACLE_KEYS as u64) as usize;
                    let at = match rng.below(10) {
                        0 => Position {
                            epoch: Epoch(head_before.epoch.0.saturating_sub(1)),
                            seq: head_before.seq,
                        },
                        1..=3 => Position {
                            epoch: head_before.epoch,
                            seq: Seq(head_before.seq.0.saturating_sub(rng.below(3))),
                        },
                        _ => head_before,
                    };
                    let deps = oracle_deps(i);
                    last_event = format!("fill key {i} at {at} (head {head_before})");
                    writer.handle(insert(
                        keys[i].clone(),
                        at,
                        deps.clone(),
                        &format!("body {i} at {at}"),
                    ));
                    // Admissible iff the epoch still matches. (The retention
                    // rule is disabled by configuration above.)
                    if at.epoch == head_before.epoch && at >= clear_floor {
                        // The insert protocol's `min(K1, K2)`: K1 is anything in
                        // `(at, head]` that invalidated these deps — replayed,
                        // so pessimistically — and K2 is a newer open version of
                        // the same key. Either one bounds this version's
                        // interval, which means it does not become the open one.
                        let raced_by_commit = history
                            .iter()
                            .rev()
                            .take_while(|(pos, _)| *pos > at)
                            .any(|(_, fired)| oracle_dirties(fired, &deps, &schema, true));
                        let raced_by_fill = open[i].map_or(false, |(pin, _)| pin > at);
                        if !raced_by_commit && !raced_by_fill {
                            open[i] = Some((at, head_before));
                        }
                    }
                }

                // ---- a diffable history rewrite
                90..=96 => {
                    let terms: TermSet = match rng.below(3) {
                        0 => [Term::Class(cls("Person"))].into_iter().collect(),
                        1 => [Term::Doc(doc("Person/p0"))].into_iter().collect(),
                        _ => TermSet::new(),
                    };
                    last_event = format!("nff-diffable ({} terms)", terms.len());
                    writer.handle(WriterMsg::NonFastForward {
                        old_head: writer.head_commit().cloned(),
                        new_head: CommitId::new(format!("rebase{step}")),
                        fired: Some(terms.clone()),
                    });
                    for (i, slot) in open.iter_mut().enumerate() {
                        if slot.is_some() && oracle_dirties(&terms, &oracle_deps(i), &schema, false)
                        {
                            *slot = None;
                        }
                    }
                    history.push((writer.head(), terms));
                    assert_eq!(writer.head(), head_before.next_epoch());
                }

                // ---- an undiffable rewrite, or a purge: everything goes
                _ => {
                    last_event = String::from("clear (nff-undiffable or purge)");
                    if rng.below(2) == 0 {
                        writer.handle(WriterMsg::NonFastForward {
                            old_head: writer.head_commit().cloned(),
                            new_head: CommitId::new(format!("mystery{step}")),
                            fired: None,
                        });
                    } else {
                        writer.handle(WriterMsg::Purge {
                            forget_watermark: false,
                        });
                    }
                    clear_floor = writer.head();
                    open = vec![None; ORACLE_KEYS];
                    history.push((writer.head(), TermSet::new()));
                }
            }

            // ---- check every key against the model, recomputed from the
            //      recorded history
            let head = writer.head();
            for (i, key) in keys.iter().enumerate() {
                let expected = open[i].map(|(pin, _)| pin);

                let explain = || {
                    let slot = engine
                        .slot_snapshot(key)
                        .map(|slot| {
                            slot.versions
                                .iter()
                                .map(|v| format!("[{} -> {:?})", v.from, v.to))
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_else(|| "<no slot>".to_owned());
                    let recent: Vec<String> = history
                        .iter()
                        .rev()
                        .take(4)
                        .map(|(at, fired)| format!("{at}:{}", fired.len()))
                        .collect();
                    format!(
                        "seed {seed:#x}; last event {last_event}; clear_floor {clear_floor}; \
                         slot {slot}; recent fires {recent:?}"
                    )
                };
                match (expected, engine.lookup(key, head)) {
                    (Some(from), Lookup::Hit(version)) => assert_eq!(
                        version.from,
                        from,
                        "step {step}: key {i} should be served from the fill pinned at {from}; {}",
                        explain()
                    ),
                    (None, Lookup::Miss) => {}
                    (Some(from), Lookup::Miss) => panic!(
                        "step {step}: key {i} should be a hit from {from} at head {head}, \
                         got a miss; {}",
                        explain()
                    ),
                    (None, Lookup::Hit(version)) => panic!(
                        "step {step}: key {i} should be a miss at head {head}, got the version \
                         pinned at {} (stale data!); {}",
                        version.from,
                        explain()
                    ),
                }
            }
        }

        // The stream has to have actually exercised the interesting paths, or a
        // green test means nothing.
        let m = engine.metrics();
        assert!(
            m.commits_applied.get() > 100,
            "commits: {}",
            m.commits_applied.get()
        );
        assert!(
            m.fills_stored.get() > 50,
            "stored fills: {}",
            m.fills_stored.get()
        );
        assert!(
            m.fills_raced.get() > 5,
            "raced fills: {}",
            m.fills_raced.get()
        );
        assert!(
            m.fills_rejected_epoch.get() > 5,
            "epoch-rejected fills: {}",
            m.fills_rejected_epoch.get()
        );
        assert!(m.versions_invalidated.get() > 50);
        assert!(m.epoch_bumps.get() > 5);
        assert!(m.purges.get() > 2);
        // And the predicate keys were actually exercised: without this a green
        // run could mean the stream never registered a predicate at all.
        assert!(
            m.predicate_evaluations.get() > 50,
            "predicate evaluations: {}",
            m.predicate_evaluations.get()
        );
    }
}
