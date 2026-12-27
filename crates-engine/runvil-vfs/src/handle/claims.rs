//! The claims ledger: the tables of who touched what, shared by every
//! scope of one storage view, region geometry, and lazy pruning.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use super::scope::{Clock, Scope, ScopeId, View};
use crate::error::VfsError;
use crate::glob::{GlobToken, compile_glob, matches_tokens, validate_glob_grammar};
use crate::path::VfsPath;
use crate::traits::ExecId;

/// Whether an operation claims read or write intent on its region.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ClaimKind {
    Read,
    Write,
}

impl fmt::Display for ClaimKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read => f.write_str("read"),
            Self::Write => f.write_str("write"),
        }
    }
}

/// One recorded access: the identity, its deterministic per-scope ordinal,
/// and its own clock entry at that moment.
#[derive(Clone, Copy)]
pub(super) struct Epoch {
    pub(super) id: ExecId,
    pub(super) ordinal: u64,
    pub(super) clock: Clock,
}

/// The bookkeeping of who touched what, shared by every scope of one
/// storage view. A claim holds for its scope's whole life - a prune only
/// collapses the epochs its own scope has ordered - and is ignored once
/// its scope ends and purged lazily.
pub(super) struct Claims {
    inner: Mutex<ClaimsTables>,
}

/// How large the tables must grow before a prune runs.
pub(super) const PRUNE_AT: usize = 4096;

/// One region's claims: the last write as a single epoch, reads as the
/// latest epoch per identity, and may-create writes the same way.
#[derive(Default)]
pub(super) struct RegionClaims {
    /// The last write epoch and its scope.
    pub(super) write: Option<(ScopeId, Epoch)>,
    /// Read epochs: the latest per identity, tagged by scope and ordinal.
    pub(super) reads: HashMap<ExecId, (ScopeId, u64, Clock)>,
    /// May-create write epochs: the latest per identity, tagged by scope and ordinal.
    pub(super) created: HashMap<ExecId, (ScopeId, u64, Clock)>,
}

pub(super) struct ClaimsTables {
    pub(super) paths: HashMap<Arc<str>, RegionClaims>,
    pub(super) children: HashMap<Arc<str>, RegionClaims>,
    pub(super) patterns: HashMap<Arc<str>, RegionClaims>,
    pub(super) subtrees: HashMap<Arc<str>, RegionClaims>,
    pub(super) ancestors: HashMap<Arc<str>, RegionClaims>,
    pub(super) scopes: HashMap<ScopeId, Weak<Scope>>,
    pub(super) entries: usize,
    pub(super) prune_at: usize,
}

fn region_mut<'a>(
    map: &'a mut HashMap<Arc<str>, RegionClaims>,
    path: &VfsPath,
) -> &'a mut RegionClaims {
    if map.contains_key(path.as_str()) {
        #[expect(clippy::expect_used, reason = "contains_key just succeeded")]
        return map.get_mut(path.as_str()).expect("key present");
    }
    map.entry(Arc::clone(path.arc())).or_default()
}

impl ClaimsTables {
    fn new() -> Self {
        Self {
            paths: HashMap::new(),
            children: HashMap::new(),
            patterns: HashMap::new(),
            subtrees: HashMap::new(),
            ancestors: HashMap::new(),
            scopes: HashMap::new(),
            entries: 0,
            prune_at: PRUNE_AT,
        }
    }

    fn conflicts(
        &self,
        scope: &Scope,
        view: &View,
        other_scope: ScopeId,
        other: ExecId,
        other_clock: Clock,
    ) -> bool {
        if other_scope == scope.id {
            return other_clock > view.seen_clock(other);
        }
        self.scopes
            .get(&other_scope)
            .and_then(Weak::upgrade)
            .is_some_and(|other| !other.ended())
    }

    fn for_each_region_mut(
        &mut self,
        include_patterns: bool,
        mut f: impl FnMut(&mut RegionClaims),
    ) {
        for region in self.paths.values_mut() {
            f(region);
        }
        for region in self.children.values_mut() {
            f(region);
        }
        if include_patterns {
            for region in self.patterns.values_mut() {
                f(region);
            }
        }
        for region in self.subtrees.values_mut() {
            f(region);
        }
        for region in self.ancestors.values_mut() {
            f(region);
        }
    }

    fn prune(&mut self) {
        self.prune_dead_scopes();
        self.prune_ordered_epochs();
        let occupied = |_: &Arc<str>, region: &mut RegionClaims| {
            region.write.is_some() || !region.reads.is_empty() || !region.created.is_empty()
        };
        self.paths.retain(occupied);
        self.children.retain(occupied);
        self.patterns.retain(occupied);
        self.subtrees.retain(occupied);
        self.ancestors.retain(occupied);
        self.entries = self.paths.len()
            + self.children.len()
            + self.patterns.len()
            + self.subtrees.len()
            + self.ancestors.len();
        self.prune_at = PRUNE_AT.max(2 * self.entries);
    }

    fn prune_dead_scopes(&mut self) {
        let mut dead: HashSet<ScopeId> = HashSet::new();
        for (&scope_id, weak) in &self.scopes {
            if weak.upgrade().is_none_or(|scope| scope.ended()) {
                dead.insert(scope_id);
            }
        }
        if dead.is_empty() {
            return;
        }
        self.for_each_region_mut(true, |region| {
            region.write = region
                .write
                .filter(|(scope_id, _)| !dead.contains(scope_id));
            region
                .reads
                .retain(|_, (scope_id, _, _)| !dead.contains(scope_id));
            region
                .created
                .retain(|_, (scope_id, _, _)| !dead.contains(scope_id));
        });
        self.scopes.retain(|scope_id, _| !dead.contains(scope_id));
    }

    fn prune_ordered_epochs(&mut self) {
        let mut live_views: HashMap<ScopeId, Vec<View>> = HashMap::new();
        for (&scope_id, weak) in &self.scopes {
            let Some(scope) = weak.upgrade() else {
                continue;
            };
            if scope.ended() {
                continue;
            }
            let inner = scope.lock();
            let views: Vec<View> = inner
                .identities
                .iter()
                .filter(|(_, identity)| identity.refs > 0 && !identity.ended)
                .map(|(&id, identity)| View {
                    id,
                    ordinal: identity.ordinal,
                    own: identity.own,
                    seen: Arc::clone(&identity.seen),
                    forked: identity.forked.as_ref().map(Arc::clone),
                })
                .collect();
            if !views.is_empty() {
                live_views.insert(scope_id, views);
            }
        }
        let ordered = |scope_id: ScopeId, epoch: Epoch| {
            live_views.get(&scope_id).is_some_and(|views| {
                views
                    .iter()
                    .all(|view| epoch.clock <= view.seen_clock(epoch.id))
            })
        };
        let mut kept: HashMap<ScopeId, Epoch> = HashMap::new();
        self.for_each_region_mut(false, |region| {
            if let Some((scope_id, epoch)) = &mut region.write
                && ordered(*scope_id, *epoch)
            {
                epoch.clock = Clock::ZERO;
            }
            collapse_ordered(&mut region.reads, &ordered, &mut kept, Keep::Marker);
            collapse_ordered(&mut region.created, &ordered, &mut kept, Keep::Marker);
        });
        for region in self.patterns.values_mut() {
            collapse_ordered(&mut region.reads, &ordered, &mut kept, Keep::PatternReader);
        }
    }
}

#[derive(Clone, Copy)]
enum Keep {
    Marker,
    // A foreign writer can see both a pattern read and a competing
    // write. Preserve the earliest ConflictPick, including its clock.
    PatternReader,
}

fn collapse_ordered(
    epochs: &mut HashMap<ExecId, (ScopeId, u64, Clock)>,
    ordered: &impl Fn(ScopeId, Epoch) -> bool,
    kept: &mut HashMap<ScopeId, Epoch>,
    keep: Keep,
) {
    if epochs.is_empty() {
        return;
    }
    epochs.retain(|&id, &mut (scope_id, ordinal, clock)| {
        let epoch = Epoch { id, ordinal, clock };
        if !ordered(scope_id, epoch) {
            return true;
        }
        let best = kept.entry(scope_id).or_insert(epoch);
        let replace = match keep {
            Keep::Marker => {
                epoch.clock > best.clock
                    || (epoch.clock == best.clock && epoch.ordinal < best.ordinal)
            }
            Keep::PatternReader => (epoch.ordinal, epoch.clock) < (best.ordinal, best.clock),
        };
        if replace {
            *best = epoch;
        }
        false
    });
    for (scope_id, epoch) in kept.drain() {
        let clock = match keep {
            Keep::Marker => Clock::ZERO,
            Keep::PatternReader => epoch.clock,
        };
        epochs.insert(epoch.id, (scope_id, epoch.ordinal, clock));
    }
}

impl Claims {
    pub(super) fn new() -> Self {
        Self {
            inner: Mutex::new(ClaimsTables::new()),
        }
    }

    pub(super) fn tables(&self) -> MutexGuard<'_, ClaimsTables> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn register_scope(&self, scope: &Arc<Scope>) {
        self.tables()
            .scopes
            .entry(scope.id)
            .or_insert_with(|| Arc::downgrade(scope));
    }

    fn claim_one(
        &self,
        scope: &Scope,
        id: ExecId,
        path: &VfsPath,
        check: fn(&ClaimsTables, &Scope, &View, &VfsPath) -> Result<(), VfsError>,
        record: fn(&mut ClaimsTables, &Scope, &View, &VfsPath),
    ) -> Result<(), VfsError> {
        let mut tables = self.tables();
        let view = scope.view(id, path)?;
        check(&tables, scope, &view, path)?;
        record(&mut tables, scope, &view, path);
        Self::finish_claim(scope, id, &mut tables, view.own, 1);
        Ok(())
    }

    pub(super) fn claim_write(
        &self,
        scope: &Scope,
        id: ExecId,
        path: &VfsPath,
    ) -> Result<(), VfsError> {
        self.claim_one(scope, id, path, Self::check_write, Self::record_write)
    }

    pub(super) fn claim_read(
        &self,
        scope: &Scope,
        id: ExecId,
        path: &VfsPath,
    ) -> Result<(), VfsError> {
        self.claim_one(scope, id, path, Self::check_read, Self::record_read)
    }

    pub(super) fn claim_subtree(
        &self,
        scope: &Scope,
        id: ExecId,
        path: &VfsPath,
    ) -> Result<(), VfsError> {
        self.claim_one(scope, id, path, Self::check_subtree, Self::record_subtree)
    }

    pub(super) fn claim_list(
        &self,
        scope: &Scope,
        id: ExecId,
        dir: &VfsPath,
    ) -> Result<(), VfsError> {
        let dir_str = dir.as_str();
        let mut tables = self.tables();
        let view = &scope.view(id, dir)?;
        let mut search = ConflictSearch::new(&tables, scope, view);
        for (path, region) in &tables.paths {
            if parent_of(path) == Some(dir_str) {
                search.check_epoch(region.write, ClaimKind::Write);
            }
        }
        for (ancestor, region) in &tables.ancestors {
            if parent_of(ancestor) == Some(dir_str) {
                search.check_map(&region.created, ClaimKind::Write);
            }
        }
        for (subtree, region) in &tables.subtrees {
            if subtree_covers(subtree, dir_str) || parent_of(subtree) == Some(dir_str) {
                search.check_epoch(region.write, ClaimKind::Write);
            }
        }
        search.finish(dir, ClaimKind::Read)?;
        region_mut(&mut tables.children, dir)
            .reads
            .insert(id, (scope.id, view.ordinal, view.own));
        Self::finish_claim(scope, id, &mut tables, view.own, 1);
        Ok(())
    }

    pub(super) fn claim_glob(
        &self,
        scope: &Scope,
        id: ExecId,
        pattern: &VfsPath,
    ) -> Result<(), VfsError> {
        let pattern_str = pattern.as_str();
        let mut tables = self.tables();
        let view = &scope.view(id, pattern)?;
        let mut search = ConflictSearch::new(&tables, scope, view);
        let tokens = compile_pattern(pattern_str);
        for (path, region) in &tables.paths {
            if tokens_match_path(tokens.as_deref(), path) {
                search.check_epoch(region.write, ClaimKind::Write);
            }
        }
        for (ancestor, region) in &tables.ancestors {
            if tokens_match_path(tokens.as_deref(), ancestor) {
                search.check_map(&region.created, ClaimKind::Write);
            }
        }
        for (subtree, region) in &tables.subtrees {
            if pattern_overlaps_subtree(pattern_str, subtree) {
                search.check_epoch(region.write, ClaimKind::Write);
            }
        }
        search.finish(pattern, ClaimKind::Read)?;
        region_mut(&mut tables.patterns, pattern)
            .reads
            .insert(id, (scope.id, view.ordinal, view.own));
        Self::finish_claim(scope, id, &mut tables, view.own, 1);
        Ok(())
    }

    pub(super) fn claim_rename(
        &self,
        scope: &Scope,
        id: ExecId,
        from: &VfsPath,
        to: &VfsPath,
    ) -> Result<(), VfsError> {
        let mut tables = self.tables();
        let view = scope.view(id, from)?;
        Self::check_subtree(&tables, scope, &view, from)?;
        Self::check_subtree(&tables, scope, &view, to)?;
        // Moving the tree can also create directories above its new root.
        Self::check_write(&tables, scope, &view, to)?;
        Self::record_subtree(&mut tables, scope, &view, from);
        Self::record_subtree(&mut tables, scope, &view, to);
        Self::record_write(&mut tables, scope, &view, to);
        Self::finish_claim(scope, id, &mut tables, view.own, 3);
        Ok(())
    }

    pub(super) fn claim_copy(
        &self,
        scope: &Scope,
        id: ExecId,
        from: &VfsPath,
        to: &VfsPath,
    ) -> Result<(), VfsError> {
        let mut tables = self.tables();
        let view = scope.view(id, from)?;
        Self::check_read(&tables, scope, &view, from)?;
        Self::check_write(&tables, scope, &view, to)?;
        Self::record_read(&mut tables, scope, &view, from);
        Self::record_write(&mut tables, scope, &view, to);
        Self::finish_claim(scope, id, &mut tables, view.own, 2);
        Ok(())
    }

    fn check_write(
        tables: &ClaimsTables,
        scope: &Scope,
        view: &View,
        path: &VfsPath,
    ) -> Result<(), VfsError> {
        let path_str = path.as_str();
        let mut search = ConflictSearch::new(tables, scope, view);
        if let Some(region) = tables.paths.get(path_str) {
            search.check_epoch(region.write, ClaimKind::Write);
            search.check_map(&region.reads, ClaimKind::Read);
        }
        if let Some(region) = tables.ancestors.get(path_str) {
            search.check_map(&region.created, ClaimKind::Write);
        }
        if let Some(parent) = parent_of(path_str)
            && let Some(region) = tables.children.get(parent)
        {
            search.check_map(&region.reads, ClaimKind::Read);
        }
        for (subtree, region) in &tables.subtrees {
            if subtree_covers(subtree, path_str) {
                search.check_epoch(region.write, ClaimKind::Write);
            }
        }
        for ancestor in may_create(path_str) {
            if let Some(parent) = parent_of(ancestor)
                && let Some(region) = tables.children.get(parent)
            {
                search.check_map(&region.reads, ClaimKind::Read);
            }
            if let Some(region) = tables.paths.get(ancestor) {
                search.check_epoch(region.write, ClaimKind::Write);
                search.check_map(&region.reads, ClaimKind::Read);
            }
        }
        for (pattern, region) in &tables.patterns {
            let tokens = compile_pattern(pattern);
            let matches_any = tokens_match_path(tokens.as_deref(), path_str)
                || may_create(path_str)
                    .any(|ancestor| tokens_match_path(tokens.as_deref(), ancestor));
            if matches_any {
                search.check_map(&region.reads, ClaimKind::Read);
            }
        }
        search.finish(path, ClaimKind::Write)
    }

    fn record_write(tables: &mut ClaimsTables, scope: &Scope, view: &View, path: &VfsPath) {
        let region = region_mut(&mut tables.paths, path);
        region.write = Some((
            scope.id,
            Epoch {
                id: view.id,
                ordinal: view.ordinal,
                clock: view.own,
            },
        ));
        region
            .reads
            .retain(|&other, &mut (other_scope, _, other_clock)| {
                other_scope != scope.id || other_clock > view.seen_clock(other)
            });
        for ancestor in may_create(path.as_str()) {
            let region = if let Some(region) = tables.ancestors.get_mut(ancestor) {
                region
            } else {
                tables.ancestors.entry(Arc::from(ancestor)).or_default()
            };
            region
                .created
                .insert(view.id, (scope.id, view.ordinal, view.own));
        }
    }

    fn check_read(
        tables: &ClaimsTables,
        scope: &Scope,
        view: &View,
        path: &VfsPath,
    ) -> Result<(), VfsError> {
        let path_str = path.as_str();
        let mut search = ConflictSearch::new(tables, scope, view);
        if let Some(region) = tables.paths.get(path_str) {
            search.check_epoch(region.write, ClaimKind::Write);
        }
        if let Some(region) = tables.ancestors.get(path_str) {
            search.check_map(&region.created, ClaimKind::Write);
        }
        for (subtree, region) in &tables.subtrees {
            if subtree_covers(subtree, path_str) {
                search.check_epoch(region.write, ClaimKind::Write);
            }
        }
        search.finish(path, ClaimKind::Read)
    }

    fn record_read(tables: &mut ClaimsTables, scope: &Scope, view: &View, path: &VfsPath) {
        region_mut(&mut tables.paths, path)
            .reads
            .insert(view.id, (scope.id, view.ordinal, view.own));
    }

    fn check_subtree(
        tables: &ClaimsTables,
        scope: &Scope,
        view: &View,
        path: &VfsPath,
    ) -> Result<(), VfsError> {
        let path_str = path.as_str();
        let mut search = ConflictSearch::new(tables, scope, view);
        for (other, region) in &tables.subtrees {
            if subtree_covers(path_str, other) || subtree_covers(other, path_str) {
                search.check_epoch(region.write, ClaimKind::Write);
            }
        }
        if let Some(parent) = parent_of(path_str)
            && let Some(region) = tables.children.get(parent)
        {
            search.check_map(&region.reads, ClaimKind::Read);
        }
        for (other, region) in &tables.paths {
            if subtree_covers(path_str, other) {
                search.check_epoch(region.write, ClaimKind::Write);
                search.check_map(&region.reads, ClaimKind::Read);
            }
        }
        for (dir, region) in &tables.children {
            if subtree_covers(path_str, dir) {
                search.check_map(&region.reads, ClaimKind::Read);
            }
        }
        for (pattern, region) in &tables.patterns {
            if pattern_overlaps_subtree(pattern, path_str) {
                search.check_map(&region.reads, ClaimKind::Read);
            }
        }
        search.finish(path, ClaimKind::Write)
    }

    fn record_subtree(tables: &mut ClaimsTables, scope: &Scope, view: &View, path: &VfsPath) {
        region_mut(&mut tables.subtrees, path).write = Some((
            scope.id,
            Epoch {
                id: view.id,
                ordinal: view.ordinal,
                clock: view.own,
            },
        ));
    }

    fn finish_claim(
        scope: &Scope,
        id: ExecId,
        tables: &mut ClaimsTables,
        tick: Clock,
        recorded: usize,
    ) {
        scope.advance(id, tick);
        tables.entries += recorded;
        if tables.entries > tables.prune_at {
            tables.prune();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ConflictPick {
    cross_scope: bool,
    other_ordinal: u64,
    other_clock: Clock,
    other_kind: ClaimKind,
}

struct ConflictSearch<'a> {
    tables: &'a ClaimsTables,
    scope: &'a Scope,
    view: &'a View,
    best: Option<ConflictPick>,
}

impl<'a> ConflictSearch<'a> {
    fn new(tables: &'a ClaimsTables, scope: &'a Scope, view: &'a View) -> Self {
        Self {
            tables,
            scope,
            view,
            best: None,
        }
    }

    fn check_epoch(&mut self, claim: Option<(ScopeId, Epoch)>, kind: ClaimKind) {
        if let Some((other_scope, epoch)) = claim {
            self.check(other_scope, epoch.id, epoch.ordinal, epoch.clock, kind);
        }
    }

    fn check_map(&mut self, claims: &HashMap<ExecId, (ScopeId, u64, Clock)>, kind: ClaimKind) {
        for (&other, &(other_scope, other_ordinal, other_clock)) in claims {
            self.check(other_scope, other, other_ordinal, other_clock, kind);
        }
    }

    fn check(
        &mut self,
        other_scope: ScopeId,
        other: ExecId,
        other_ordinal: u64,
        other_clock: Clock,
        other_kind: ClaimKind,
    ) {
        if !self
            .tables
            .conflicts(self.scope, self.view, other_scope, other, other_clock)
        {
            return;
        }
        let pick = ConflictPick {
            cross_scope: other_scope != self.scope.id,
            other_ordinal,
            other_clock,
            other_kind,
        };
        if self.best.is_none_or(|current| pick < current) {
            self.best = Some(pick);
        }
    }

    fn finish(self, path: &VfsPath, kind: ClaimKind) -> Result<(), VfsError> {
        match self.best {
            Some(pick) => Err(conflict(path, self.view.ordinal, kind, pick)),
            None => Ok(()),
        }
    }
}

fn conflict(path: &VfsPath, ordinal: u64, kind: ClaimKind, pick: ConflictPick) -> VfsError {
    let detail = if pick.cross_scope {
        format!(
            "{kind} on {path} by identity #{ordinal} conflicts with a {} claim from another scope",
            pick.other_kind
        )
    } else {
        format!(
            "{kind} on {path} by identity #{ordinal} conflicts with a {} claim by identity #{}",
            pick.other_kind, pick.other_ordinal
        )
    };
    VfsError::Conflict {
        path: path.to_string(),
        detail,
    }
}

/// The parent directory of `path`, or `None` at the namespace root.
fn parent_of(path: &str) -> Option<&str> {
    if path == "/" {
        return None;
    }
    let (parent, _) = path.rsplit_once('/')?;
    Some(if parent.is_empty() { "/" } else { parent })
}

/// The ancestors a write to `path` may create, nearest first, excluding
/// the namespace root.
fn may_create(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(
        path.rsplit_once('/')
            .map(|(parent, _)| parent)
            .filter(|parent| !parent.is_empty()),
        |rest| {
            rest.rsplit_once('/')
                .map(|(parent, _)| parent)
                .filter(|parent| !parent.is_empty())
        },
    )
}

/// Whether `subtree` covers `path`.
fn subtree_covers(subtree: &str, path: &str) -> bool {
    subtree == "/"
        || path == subtree
        || path
            .strip_prefix(subtree)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Compiles a canonical glob `pattern` once for repeated matching.
fn compile_pattern(pattern: &str) -> Option<Vec<GlobToken>> {
    validate_glob_grammar(pattern)
        // lint-allow(swallowed-error): invalid glob pattern conservatively matches everything
        .ok()
        .map(|()| compile_glob(pattern.as_bytes()))
}

/// Whether a compiled pattern matches `path`.
fn tokens_match_path(tokens: Option<&[GlobToken]>, path: &str) -> bool {
    tokens.is_none_or(|compiled| matches_tokens(compiled, path.as_bytes()))
}

/// Splits a canonical path into its non-empty `/`-separated segments.
pub(crate) fn path_segments(path: &str) -> impl Iterator<Item = &str> {
    let trimmed = path.trim_start_matches('/');
    (!trimmed.is_empty())
        .then(|| trimmed.split('/'))
        .into_iter()
        .flatten()
}

enum PatternSegment<'a> {
    DoubleStar,
    Literal(&'a str),
    Wildcard(Vec<GlobToken>),
}

/// Whether `pattern` can match `subtree` itself or any descendant under `subtree`.
fn pattern_overlaps_subtree(pattern: &str, subtree: &str) -> bool {
    if validate_glob_grammar(pattern).is_err() {
        return true;
    }
    let pat_segs: Vec<PatternSegment<'_>> = path_segments(pattern)
        .map(|seg| {
            if seg == "**" {
                PatternSegment::DoubleStar
            } else if seg.contains('*') {
                PatternSegment::Wildcard(compile_glob(seg.as_bytes()))
            } else {
                PatternSegment::Literal(seg)
            }
        })
        .collect();
    let mut sub_segs = path_segments(subtree).peekable();
    if pat_segs.is_empty() {
        return sub_segs.peek().is_none();
    }
    if sub_segs.peek().is_none() {
        return true;
    }
    let m = pat_segs.len();
    let mut reach = vec![false; m + 1];
    let mut next = vec![false; m + 1];
    reach[0] = true;
    for i in 0..m {
        if reach[i] && matches!(pat_segs[i], PatternSegment::DoubleStar) {
            reach[i + 1] = true;
        }
    }
    for sub in sub_segs {
        next.fill(false);
        for i in 0..m {
            if !reach[i] {
                continue;
            }
            match &pat_segs[i] {
                PatternSegment::DoubleStar => {
                    next[i] = true;
                    next[i + 1] = true;
                }
                PatternSegment::Literal(lit) if *lit == sub => {
                    next[i + 1] = true;
                }
                PatternSegment::Wildcard(tokens) if matches_tokens(tokens, sub.as_bytes()) => {
                    next[i + 1] = true;
                }
                _ => {}
            }
        }
        for i in 0..m {
            if next[i] && matches!(pat_segs[i], PatternSegment::DoubleStar) {
                next[i + 1] = true;
            }
        }
        std::mem::swap(&mut reach, &mut next);
    }
    reach.into_iter().any(|matched| matched)
}
