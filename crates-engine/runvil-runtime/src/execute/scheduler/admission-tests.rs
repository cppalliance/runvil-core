//! Tests for the factored [`TaskQueue`] and the scheduler's slot handoff:
//! resumptions precede fresh spawns, one pass counts each admission against
//! the next, a task holds a slot at its owner and every ancestor, full
//! subtrees are skipped without scanning waiting work, cancellation and
//! limit updates refresh published tickets, and nested `call` chains release
//! and retake their enclosing task's slots.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;

use runvil_engine_types::ids::ChainId;
use runvil_types::ErrorCode;

use super::super::chain::{ChainIndex, ChainKind, Parked};
use super::{RESUME_RANK, SpawnRecord, TaskQueue};
use crate::test_support::scenario::Scenario;

/// Lightweight chain tree for testing [`TaskQueue`] without constructing
/// prompts or Lua VMs.
#[derive(Default)]
struct Tree {
    nodes: Vec<(Option<ChainIndex>, NonZeroUsize, usize)>,
}

impl Tree {
    fn push(&mut self, parent: Option<ChainIndex>, limit: usize) -> ChainIndex {
        let depth = parent.map_or(0, |p| self.nodes[p.index()].2 + 1);
        let index = u32::try_from(self.nodes.len()).expect("small test tree");
        let limit = NonZeroUsize::new(limit).expect("positive limit");
        self.nodes.push((parent, limit, depth));
        ChainIndex::for_test(index)
    }

    fn root(&mut self, limit: usize) -> ChainIndex {
        self.push(None, limit)
    }

    fn child(&mut self, owner: ChainIndex, limit: usize) -> ChainIndex {
        self.push(Some(owner), limit)
    }

    fn lookup(&self, id: ChainIndex) -> (Option<ChainIndex>, NonZeroUsize) {
        let (parent, limit, _) = self.nodes[id.index()];
        (parent, limit)
    }

    fn depth(&self, id: ChainIndex) -> usize {
        self.nodes[id.index()].2
    }

    fn set_limit(&mut self, id: ChainIndex, limit: usize) -> NonZeroUsize {
        let limit = NonZeroUsize::new(limit).expect("positive limit");
        self.nodes[id.index()].1 = limit;
        limit
    }
}

/// Checks the structural invariants of `queue` against `tree`.
fn assert_invariants(queue: &TaskQueue, tree: &Tree) {
    let mut child_counts = BTreeMap::<ChainIndex, usize>::new();
    for node in queue.nodes.values() {
        if let Some(parent) = node.parent {
            *child_counts.entry(parent).or_default() += 1;
        }
    }
    let mut used_counts = BTreeMap::<ChainIndex, usize>::new();
    for &owner in queue.holding.values() {
        let mut cur = Some(owner);
        while let Some(ancestor) = cur {
            assert!(queue.nodes[&ancestor].used >= 1);
            *used_counts.entry(ancestor).or_default() += 1;
            cur = tree.lookup(ancestor).0;
        }
    }
    let mut seen_waiting = BTreeMap::new();
    for (&id, node) in &queue.nodes {
        let (expected_parent, expected_limit) = tree.lookup(id);
        assert_eq!(node.parent, expected_parent);
        assert_eq!(node.limit, expected_limit);
        assert!(!node.is_idle(), "idle nodes leave the table immediately");
        assert_eq!(
            node.live_children,
            child_counts.get(&id).copied().unwrap_or(0)
        );
        assert_eq!(node.used, used_counts.get(&id).copied().unwrap_or(0));
        assert_eq!(node.published, node.best(id));
        if let Some((key, winner)) = node.published {
            if let Some(parent) = node.parent {
                assert_eq!(queue.nodes[&parent].open_children.get(&key), Some(&winner));
            } else {
                assert_eq!(queue.open_roots.get(&key), Some(&winner));
            }
        }
        for (&key, &(chain, _)) in &node.own {
            assert!(seen_waiting.insert(chain, (id, key)).is_none());
        }
    }
    assert_eq!(queue.waiting, seen_waiting);
}

fn spawn(queue: &mut TaskQueue, tree: &mut Tree, owner: ChainIndex) -> ChainIndex {
    let id = tree.child(owner, 1);
    queue.submit(owner, tree.depth(id), id, id, |c| tree.lookup(c));
    id
}

fn resume(queue: &mut TaskQueue, tree: &Tree, chain: ChainIndex, holder: ChainIndex) {
    let owner = tree.lookup(holder).0.expect("a task has an owner");
    queue.submit(owner, RESUME_RANK, chain, holder, |c| tree.lookup(c));
}

fn admit(queue: &mut TaskQueue, tree: &Tree) -> Vec<ChainIndex> {
    assert_invariants(queue, tree);
    let out = queue.admit();
    assert_invariants(queue, tree);
    out
}

fn waiting_in_arrival_order(queue: &TaskQueue) -> Vec<ChainIndex> {
    let mut items: Vec<_> = queue
        .waiting
        .iter()
        .map(|(&chain, &(_, (_, seq)))| (seq, chain))
        .collect();
    items.sort_unstable_by_key(|&(seq, _)| seq);
    items.into_iter().map(|(_, chain)| chain).collect()
}

#[test]
fn a_blocked_queue_inspects_zero_candidates_and_retries_on_release() {
    let mut tree = Tree::default();
    let mut queue = TaskQueue::default();
    let root = tree.root(1);
    let first = spawn(&mut queue, &mut tree, root);
    let second = spawn(&mut queue, &mut tree, root);
    assert_eq!(admit(&mut queue, &tree), [first]);
    assert_eq!(queue.admit_steps, 1);

    assert!(admit(&mut queue, &tree).is_empty());
    assert_eq!(queue.admit_steps, 1);
    assert!(queue.waiting.contains_key(&second));

    queue.release(first);
    assert_eq!(admit(&mut queue, &tree), [second]);
    assert_eq!(queue.admit_steps, 2);
}

#[test]
fn resumed_chains_precede_fresh_spawns() {
    let mut tree = Tree::default();
    let mut queue = TaskQueue::default();
    let root = tree.root(1);
    let waiter = spawn(&mut queue, &mut tree, root);
    assert_eq!(admit(&mut queue, &tree), [waiter]);
    queue.release(waiter);

    let fresh = spawn(&mut queue, &mut tree, root);
    resume(&mut queue, &tree, waiter, waiter);
    assert_eq!(
        admit(&mut queue, &tree),
        [waiter],
        "the resumption takes the one slot though the spawn arrived first"
    );
    assert!(queue.waiting.contains_key(&fresh));
}

#[test]
fn a_partial_resumption_pass_skips_blocked_parents_and_drains_in_wake_order() {
    let mut tree = Tree::default();
    let mut queue = TaskQueue::default();
    let root = tree.root(2);
    let parent = tree.child(root, 1);
    let first = tree.child(parent, 1);
    let middle = tree.child(root, 1);
    let last = tree.child(parent, 1);
    let blocker = spawn(&mut queue, &mut tree, parent);
    assert_eq!(admit(&mut queue, &tree), [blocker]);
    for id in [first, middle, last] {
        resume(&mut queue, &tree, id, id);
    }

    let before = queue.admit_steps;
    assert_eq!(admit(&mut queue, &tree), [middle]);
    assert_eq!(queue.admit_steps - before, 1);
    assert_eq!(waiting_in_arrival_order(&queue), [first, last]);
    assert!(admit(&mut queue, &tree).is_empty());
    assert_eq!(queue.admit_steps - before, 1);

    queue.release(blocker);
    assert_eq!(admit(&mut queue, &tree), [first]);
    queue.release(first);
    assert_eq!(admit(&mut queue, &tree), [last]);
    queue.release(middle);
    queue.release(last);
    assert!(queue.nodes.is_empty());
}

#[test]
fn a_partial_spawn_pass_visits_only_admitted_spawns_and_keeps_waiting_order() {
    let mut tree = Tree::default();
    let mut queue = TaskQueue::default();
    let root = tree.root(5);
    let busy = tree.child(root, 1);
    let free = tree.child(root, 4);
    let blocker = spawn(&mut queue, &mut tree, busy);
    assert_eq!(admit(&mut queue, &tree), [blocker]);

    let front = spawn(&mut queue, &mut tree, busy);
    let selected: [_; 4] = std::array::from_fn(|_| spawn(&mut queue, &mut tree, free));
    let tail: [_; 5] = std::array::from_fn(|_| spawn(&mut queue, &mut tree, free));
    let before = queue.admit_steps;

    assert_eq!(admit(&mut queue, &tree), selected);
    assert_eq!(queue.admit_steps - before, selected.len());
    assert_eq!(
        waiting_in_arrival_order(&queue),
        [front, tail[0], tail[1], tail[2], tail[3], tail[4]]
    );
    queue.release(blocker);
    assert_eq!(admit(&mut queue, &tree), [front]);
}

#[test]
fn one_pass_counts_each_admission_against_the_next() {
    let mut tree = Tree::default();
    let mut queue = TaskQueue::default();
    let root = tree.root(1);
    let first = spawn(&mut queue, &mut tree, root);
    let second = spawn(&mut queue, &mut tree, root);
    assert_eq!(admit(&mut queue, &tree), [first]);
    assert!(!queue.waiting.contains_key(&first));
    assert!(queue.waiting.contains_key(&second));
}

#[test]
fn cancellation_removes_waiting_spawns_resumptions_and_held_slots() {
    let mut tree = Tree::default();
    let mut queue = TaskQueue::default();
    let root = tree.root(1);
    let running = spawn(&mut queue, &mut tree, root);
    assert_eq!(admit(&mut queue, &tree), [running]);
    let aborted_spawn = spawn(&mut queue, &mut tree, root);
    let waking = tree.child(root, 1);
    resume(&mut queue, &tree, waking, waking);

    assert!(queue.cancel(waking));
    assert!(!queue.cancel(waking));
    queue.drop_aborted(aborted_spawn);
    assert!(!queue.waiting.contains_key(&aborted_spawn));
    queue.drop_aborted(running);
    assert!(queue.nodes.is_empty());

    let next = spawn(&mut queue, &mut tree, root);
    assert_eq!(admit(&mut queue, &tree), [next]);
    queue.clear();
    assert!(queue.nodes.is_empty());
    assert!(queue.waiting.is_empty());
    assert!(queue.holding.is_empty());
}

#[test]
fn completed_subtrees_leave_the_node_table_empty() {
    let mut tree = Tree::default();
    let mut queue = TaskQueue::default();
    let root = tree.root(1);
    for _ in 0..32 {
        let historical = spawn(&mut queue, &mut tree, root);
        assert_eq!(admit(&mut queue, &tree), [historical]);
        queue.release(historical);
    }
    assert!(queue.nodes.is_empty());

    let running = spawn(&mut queue, &mut tree, root);
    assert_eq!(admit(&mut queue, &tree), [running]);
    assert_eq!(queue.nodes.keys().copied().collect::<Vec<_>>(), [root]);

    let owner = tree.child(root, 1);
    let child = spawn(&mut queue, &mut tree, owner);
    assert!(admit(&mut queue, &tree).is_empty());
    assert_eq!(
        queue.nodes.keys().copied().collect::<Vec<_>>(),
        [root, owner]
    );

    queue.release(running);
    assert_eq!(admit(&mut queue, &tree), [child]);
    queue.release(child);
    assert!(queue.nodes.is_empty());
}

#[test]
fn a_task_holds_a_slot_at_its_owner_and_every_ancestor() {
    let mut tree = Tree::default();
    let mut queue = TaskQueue::default();
    let root = tree.root(2);
    let child = spawn(&mut queue, &mut tree, root);
    let grandchild = spawn(&mut queue, &mut tree, child);
    assert_eq!(admit(&mut queue, &tree), [grandchild, child]);

    let sibling = spawn(&mut queue, &mut tree, root);
    assert!(admit(&mut queue, &tree).is_empty());
    queue.release(grandchild);
    assert_eq!(admit(&mut queue, &tree), [sibling]);
}

#[test]
fn deepest_spawns_precede_shallower_spawns_with_fifo_tie_break() {
    let mut tree = Tree::default();
    let mut queue = TaskQueue::default();
    let root = tree.root(1);
    let outer1 = spawn(&mut queue, &mut tree, root);
    let outer2 = spawn(&mut queue, &mut tree, root);
    assert_eq!(admit(&mut queue, &tree), [outer1]);
    queue.release(outer1);

    let inner1 = spawn(&mut queue, &mut tree, outer1);
    let inner2 = spawn(&mut queue, &mut tree, outer1);
    assert_eq!(admit(&mut queue, &tree), [inner1]);
    queue.release(inner1);
    assert_eq!(admit(&mut queue, &tree), [inner2]);
    queue.release(inner2);
    assert_eq!(admit(&mut queue, &tree), [outer2]);
}

#[test]
fn raising_a_chains_limit_publishes_its_waiting_spawns() {
    let mut tree = Tree::default();
    let mut queue = TaskQueue::default();
    let root = tree.root(2);
    let owner = tree.child(root, 1);
    let first = spawn(&mut queue, &mut tree, owner);
    let second = spawn(&mut queue, &mut tree, owner);
    assert_eq!(admit(&mut queue, &tree), [first]);
    assert!(admit(&mut queue, &tree).is_empty());

    let raised = tree.set_limit(owner, 2);
    queue.set_limit(owner, raised);
    assert_eq!(admit(&mut queue, &tree), [second]);
}

#[test]
fn draining_a_wide_spawn_queue_under_a_single_slot_visits_each_task_once() {
    let mut tree = Tree::default();
    let mut queue = TaskQueue::default();
    let root = tree.root(1);
    let spawned: Vec<_> = (0..512)
        .map(|_| spawn(&mut queue, &mut tree, root))
        .collect();

    for &expected in &spawned {
        assert_eq!(admit(&mut queue, &tree), [expected]);
        assert!(admit(&mut queue, &tree).is_empty());
        queue.release(expected);
    }
    assert_eq!(queue.admit_steps, spawned.len());
    assert!(queue.nodes.is_empty());
}

#[test]
fn many_blocked_sibling_owners_add_zero_work_to_an_active_owner() {
    let mut tree = Tree::default();
    let mut queue = TaskQueue::default();
    let root = tree.root(1_024);
    for _ in 0..256 {
        let busy = tree.child(root, 1);
        let running = spawn(&mut queue, &mut tree, busy);
        assert_eq!(admit(&mut queue, &tree), [running]);
        spawn(&mut queue, &mut tree, busy);
        spawn(&mut queue, &mut tree, busy);
    }
    let active = tree.child(root, 1);
    let before = queue.admit_steps;

    for _ in 0..256 {
        let work = spawn(&mut queue, &mut tree, active);
        assert_eq!(admit(&mut queue, &tree), [work]);
        assert!(admit(&mut queue, &tree).is_empty());
        queue.release(work);
    }
    assert_eq!(queue.admit_steps - before, 256);
}

#[test]
fn scheduler_slot_owner_tracks_tasks_and_nested_calls_while_exempting_the_main_walk() {
    let mut rig = Scenario::one("return 'done'").into_rig();
    let sched = rig.scheduler_for_test();
    let limit = NonZeroUsize::MIN;
    let root = sched
        .chains
        .push(super::super::chain::Chain::for_test(
            ChainId::root(),
            ChainKind::Root,
            limit,
        ))
        .expect("arena room");
    let main_call = sched
        .chains
        .push(super::super::chain::Chain::for_test(
            ChainId::root().child(0),
            ChainKind::Call { parent: root },
            limit,
        ))
        .expect("arena room");
    assert_eq!(sched.chains[root].slot_owner, None);
    assert_eq!(sched.chains[main_call].slot_owner, None);
    sched.park_for_wait(main_call, true);
    assert!(
        !sched
            .wake_for_slots(main_call)
            .expect("main walk is exempt")
    );

    let task = sched
        .chains
        .push(super::super::chain::Chain::for_test(
            ChainId::root().child(1),
            ChainKind::Task { owner: root },
            limit,
        ))
        .expect("arena room");
    let nested_call = sched
        .chains
        .push(super::super::chain::Chain::for_test(
            ChainId::root().child(1).child(0),
            ChainKind::Call { parent: task },
            limit,
        ))
        .expect("arena room");
    assert_eq!(sched.chains[task].slot_owner, Some(task));
    assert_eq!(sched.chains[nested_call].slot_owner, Some(task));

    sched.chains[task].parked = Some(Parked::Unstarted(SpawnRecord {
        has_own_args: false,
        section: "Main".to_owned(),
    }));
    assert!(matches!(
        sched.wake_for_slots(nested_call),
        Err(err) if err.code == ErrorCode::Internal
    ));
    assert!(sched.admission.waiting.is_empty());

    sched.chains[task].parked = None;
    let chains = &sched.chains;
    sched.admission.hold_for_test(task, root, |c| {
        (chains[c].kind.enclosing(), chains[c].concurrency)
    });
    sched.park_for_wait(nested_call, false);
    assert!(
        !sched
            .wake_for_slots(nested_call)
            .expect("timer wait kept slots")
    );

    sched.park_for_wait(nested_call, true);
    assert!(
        sched
            .wake_for_slots(nested_call)
            .expect("task wait released slots")
    );
    assert_eq!(sched.admission.admit(), [nested_call]);
}
