//! Tests for admission alone over a small chain tree, one rule each:
//! resumed chains are admitted before fresh spawns, one pass counts each
//! admission against the next, a task holds a slot at its owner and every
//! ancestor, a task wait gives those slots back and a timer-only wait keeps
//! them, a call chain gives them back through its nearest holding ancestor,
//! an aborted chain leaves admission, and a pass that fails leaves
//! admission as it found it.

use std::num::NonZeroUsize;

use runvil_engine_types::ids::ChainId;
use runvil_types::ErrorCode;
use runvil_vfs::{Origin, VfsRef};

use super::super::chain::{Chain, ChainArena, ChainIndex, ChainKind};
use super::super::tasks::{TaskArena, TaskBacking};
use super::{Admission, Admit, ChainTree, SlotCounts, SpawnRecord};

/// The arenas a [`ChainTree`] reads, built up one chain at a time.
struct Tree {
    chains: ChainArena,
    tasks: TaskArena,
}

impl Tree {
    fn new() -> Tree {
        Tree {
            chains: ChainArena::new(),
            tasks: TaskArena::default(),
        }
    }

    fn view(&self) -> ChainTree<'_> {
        ChainTree {
            chains: &self.chains,
            tasks: &self.tasks,
        }
    }

    /// Pushes a chain of `kind` that admits at most `limit` tasks at once.
    fn push(&mut self, kind: ChainKind, limit: usize) -> ChainIndex {
        let index = u32::try_from(self.chains.len()).expect("the test tree is small");
        let limit = NonZeroUsize::new(limit).expect("a limit is positive");
        let chain = Chain::for_test(ChainId::root().child(index), kind, limit);
        self.chains.push(chain).expect("the arena has room")
    }

    fn root(&mut self, limit: usize) -> ChainIndex {
        self.push(ChainKind::Root, limit)
    }

    /// Pushes a task chain that `owner` owns, with its entry.
    fn task(&mut self, owner: ChainIndex, limit: usize) -> ChainIndex {
        let id = self.push(ChainKind::Task, limit);
        let access = VfsRef::default()
            .acquire(Origin::new("admission-test"))
            .expect("the default backend acquires");
        let backing = TaskBacking::Chain {
            chain: id,
            exec: access.id(),
        };
        let task = self.chains[id].task.clone();
        self.tasks
            .insert(task, backing, owner, "worker".to_owned(), None);
        id
    }

    /// Pushes a `call` child that `parent` is blocked on.
    fn call(&mut self, parent: ChainIndex) -> ChainIndex {
        self.push(ChainKind::Call { parent }, 1)
    }
}

/// Spawns a task `owner` owns and queues it for admission.
fn spawn(admission: &mut Admission, tree: &mut Tree, owner: ChainIndex) -> ChainIndex {
    let id = tree.task(owner, 1);
    let record = SpawnRecord {
        has_own_args: false,
        section: format!("spawned {}", id.index()),
    };
    admission.enqueue_spawn(id, record);
    id
}

/// What one admission pass admitted, in order.
#[derive(Debug, PartialEq, Eq)]
enum Admitted {
    Resumed(ChainIndex),
    Started(ChainIndex),
}

fn plan(admission: &mut Admission, tree: &Tree) -> Vec<Admitted> {
    admission
        .plan(&tree.view())
        .expect("every queued chain is a task")
        .into_iter()
        .map(|admit| match admit {
            Admit::Resumed(id) => Admitted::Resumed(id),
            Admit::Started(id, record) => {
                assert_eq!(
                    record.section,
                    format!("spawned {}", id.index()),
                    "a start carries its own spawn record"
                );
                Admitted::Started(id)
            }
        })
        .collect()
}

#[test]
fn a_blocked_spawn_queue_needs_no_ranking_storage_and_can_retry() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(1);
    let first = spawn(&mut admission, &mut tree, root);
    let second = spawn(&mut admission, &mut tree, root);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(first)]);

    let mut used = SlotCounts::default();
    tree.view().count_slot(&mut used, first);
    assert_eq!(admission.rank_spawns(&tree.view(), &used).capacity(), 0);
    assert!(plan(&mut admission, &tree).is_empty());
    assert!(admission.is_queued(second));

    admission.park(first, &tree.view(), true);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(second)]);
}

#[test]
fn resumed_chains_are_admitted_before_fresh_spawns() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(1);
    let waiter = spawn(&mut admission, &mut tree, root);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(waiter)]);
    admission.park(waiter, &tree.view(), true);
    let fresh = spawn(&mut admission, &mut tree, root);
    assert!(admission.wake(waiter, &tree.view()));
    assert_eq!(
        plan(&mut admission, &tree),
        [Admitted::Resumed(waiter)],
        "the resumption takes the one slot though the spawn queued first"
    );
    assert!(admission.is_queued(fresh));
}

#[test]
fn a_partial_pass_keeps_blocked_resumptions_in_the_original_queue() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(2);
    let parent = tree.task(root, 1);
    let first = tree.task(parent, 1);
    let middle = tree.task(root, 1);
    let last = tree.task(parent, 1);
    let blocker = spawn(&mut admission, &mut tree, parent);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(blocker)]);
    for id in [first, middle, last] {
        assert!(admission.wake(id, &tree.view()));
    }

    let front = admission.resuming.as_slices().0.as_ptr();
    assert_eq!(plan(&mut admission, &tree), [Admitted::Resumed(middle)]);
    assert_eq!(admission.resuming, [(first, first), (last, last)]);
    assert_eq!(admission.resuming.as_slices().0.as_ptr(), front);
    assert!(plan(&mut admission, &tree).is_empty());

    admission.release(blocker);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Resumed(first)]);
    admission.release(first);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Resumed(last)]);
    assert_eq!(admission.resuming.capacity(), 0);
}

#[test]
fn a_partial_pass_leaves_the_blocked_spawn_prefix_in_place() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(5);
    let busy = tree.task(root, 1);
    let free = tree.task(root, 4);
    let blocker = spawn(&mut admission, &mut tree, busy);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(blocker)]);

    let front = spawn(&mut admission, &mut tree, busy);
    let selected: [_; 4] = std::array::from_fn(|_| spawn(&mut admission, &mut tree, free));
    let tail: [_; 5] = std::array::from_fn(|_| spawn(&mut admission, &mut tree, free));
    let address = admission.spawned.as_slices().0.as_ptr();
    let section = admission.spawned[0].1.section.as_ptr();

    assert_eq!(plan(&mut admission, &tree), selected.map(Admitted::Started));
    assert_eq!(admission.spawned.as_slices().0.as_ptr(), address);
    assert_eq!(admission.spawned[0].1.section.as_ptr(), section);
    let waiting: Vec<_> = admission.spawned.iter().map(|(id, _)| *id).collect();
    assert_eq!(
        waiting,
        [front, tail[0], tail[1], tail[2], tail[3], tail[4]]
    );
    admission.release(blocker);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(front)]);
}

#[test]
fn one_pass_counts_each_admission_against_the_next() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(1);
    let first = spawn(&mut admission, &mut tree, root);
    let second = spawn(&mut admission, &mut tree, root);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(first)]);
    assert!(!admission.is_queued(first));
    assert!(admission.is_queued(second));
}

#[test]
fn spawn_membership_survives_priority_removal_abort_and_append() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(1);
    let parent = spawn(&mut admission, &mut tree, root);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(parent)]);
    admission.park(parent, &tree.view(), true);

    let first = spawn(&mut admission, &mut tree, root);
    let gap = tree.call(root);
    let deeper = spawn(&mut admission, &mut tree, parent);
    let last = spawn(&mut admission, &mut tree, root);
    assert!(admission.is_queued(deeper));
    assert!(!admission.is_queued(gap));
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(deeper)]);
    assert!(admission.is_queued(first));
    assert!(!admission.is_queued(deeper));
    assert!(admission.is_queued(last));

    admission.drop_aborted(first);
    let appended = spawn(&mut admission, &mut tree, root);
    assert!(!admission.is_queued(first));
    assert!(admission.is_queued(last));
    assert!(admission.is_queued(appended));
    admission.clear();
    assert!(!admission.is_queued(appended));
}

#[test]
fn slot_counters_only_grow_for_charged_ancestors_beyond_the_root() {
    let mut tree = Tree::new();
    let root = tree.root(1);
    let running = tree.task(root, 1);
    let owner = tree.task(root, 1);
    let child = tree.task(owner, 1);
    let view = tree.view();
    let mut used = SlotCounts::default();

    view.count_slot(&mut used, running);
    assert!(!view.can_admit(&used, child));
    assert_eq!(used.count_at(root), 1);
    assert_eq!(used.count_at(owner), 0);
    assert_eq!(used.others.capacity(), 0);

    let mut next = SlotCounts::default();
    assert!(view.can_admit(&next, child));
    view.count_slot(&mut next, child);
    assert_eq!(next.count_at(owner), 1);
    assert_eq!(next.count_at(root), 1);
    assert_eq!(next.others.len(), 1);
    assert!(!view.can_admit(&next, running));
}

#[test]
fn a_task_holds_a_slot_at_its_owner_and_every_ancestor() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(2);
    let child = spawn(&mut admission, &mut tree, root);
    let grandchild = spawn(&mut admission, &mut tree, child);
    assert_eq!(
        plan(&mut admission, &tree),
        [Admitted::Started(grandchild), Admitted::Started(child)]
    );
    let sibling = spawn(&mut admission, &mut tree, root);
    assert_eq!(
        plan(&mut admission, &tree),
        [],
        "the grandchild's slot counts against the root"
    );
    admission.release(grandchild);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(sibling)]);
}

#[test]
fn deepest_spawns_are_admitted_before_shallower_spawns_with_fifo_tie_break() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(1);
    let outer1 = spawn(&mut admission, &mut tree, root);
    let outer2 = spawn(&mut admission, &mut tree, root);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(outer1)]);
    admission.park(outer1, &tree.view(), true);
    let inner1 = spawn(&mut admission, &mut tree, outer1);
    let inner2 = spawn(&mut admission, &mut tree, outer1);
    assert_eq!(
        plan(&mut admission, &tree),
        [Admitted::Started(inner1)],
        "deeper inner1 runs before shallower outer2"
    );
    admission.release(inner1);
    assert_eq!(
        plan(&mut admission, &tree),
        [Admitted::Started(inner2)],
        "equal-depth inner2 follows inner1 in FIFO order before outer2"
    );
    admission.release(inner2);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(outer2)]);
}

#[test]
fn a_task_wait_gives_its_slots_back_until_the_wake_takes_them_again() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(1);
    let waiter = spawn(&mut admission, &mut tree, root);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(waiter)]);
    let queued = spawn(&mut admission, &mut tree, root);
    assert_eq!(plan(&mut admission, &tree), []);
    admission.park(waiter, &tree.view(), true);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(queued)]);
    assert!(
        admission.wake(waiter, &tree.view()),
        "a task that gave its slots back waits to take them again"
    );
    assert_eq!(
        plan(&mut admission, &tree),
        [],
        "the slot is the queued task's now"
    );
    admission.release(queued);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Resumed(waiter)]);
}

#[test]
fn a_timer_only_wait_keeps_its_slots_and_its_wake_resumes_inline() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(1);
    let waiter = spawn(&mut admission, &mut tree, root);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(waiter)]);
    spawn(&mut admission, &mut tree, root);
    admission.park(waiter, &tree.view(), false);
    assert_eq!(plan(&mut admission, &tree), []);
    assert!(!admission.wake(waiter, &tree.view()));
}

#[test]
fn a_call_chain_gives_slots_back_through_its_nearest_holding_ancestor() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(1);
    let task = spawn(&mut admission, &mut tree, root);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(task)]);
    let call = tree.call(task);
    let nested = tree.call(call);
    let queued = spawn(&mut admission, &mut tree, root);
    admission.park(nested, &tree.view(), true);
    assert_eq!(
        plan(&mut admission, &tree),
        [Admitted::Started(queued)],
        "the task the nested call runs inside gave its slot back"
    );
    assert!(admission.wake(nested, &tree.view()));
    admission.release(queued);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Resumed(nested)]);
    spawn(&mut admission, &mut tree, root);
    assert_eq!(
        plan(&mut admission, &tree),
        [],
        "the resumption took the task's slot back"
    );
}

#[test]
fn a_call_chain_in_the_main_walk_has_no_slots_to_give_back() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(1);
    let call = tree.call(root);
    admission.park(call, &tree.view(), true);
    assert!(!admission.wake(call, &tree.view()));
}

#[test]
fn an_aborted_chain_leaves_its_queue_and_its_slots() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(1);
    let running = spawn(&mut admission, &mut tree, root);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(running)]);
    let aborted = spawn(&mut admission, &mut tree, root);
    admission.drop_aborted(aborted);
    assert!(!admission.is_queued(aborted));
    admission.drop_aborted(running);
    let next = spawn(&mut admission, &mut tree, root);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(next)]);
}

#[test]
fn a_resumption_whose_slots_belong_to_no_admitted_task_is_an_internal_error() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(1);
    let queued = spawn(&mut admission, &mut tree, root);
    assert!(admission.wake(queued, &tree.view()));
    assert!(matches!(
        admission.plan(&tree.view()),
        Err(error) if error.code == ErrorCode::Internal
    ));
    assert!(admission.resuming.contains(&(queued, queued)));
}

#[test]
fn a_pass_that_fails_on_an_internal_error_leaves_admission_as_it_found_it() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(2);
    let task = spawn(&mut admission, &mut tree, root);
    let call = tree.call(root);
    admission.enqueue_spawn(
        call,
        SpawnRecord {
            has_own_args: false,
            section: "not a task".to_owned(),
        },
    );
    assert!(matches!(
        admission.plan(&tree.view()),
        Err(error) if error.code == ErrorCode::Internal
    ));
    assert!(admission.is_queued(task));
    assert!(!admission.holding.contains(&task));
}

#[test]
fn a_pass_that_fails_after_admitting_a_resumption_leaves_its_slots_given_back() {
    let mut tree = Tree::new();
    let mut admission = Admission::default();
    let root = tree.root(2);
    let task = spawn(&mut admission, &mut tree, root);
    assert_eq!(plan(&mut admission, &tree), [Admitted::Started(task)]);
    let call = tree.call(task);
    admission.park(call, &tree.view(), true);
    assert!(admission.wake(call, &tree.view()));
    let stray = tree.call(root);
    admission.enqueue_spawn(
        stray,
        SpawnRecord {
            has_own_args: false,
            section: "not a task".to_owned(),
        },
    );
    assert!(matches!(
        admission.plan(&tree.view()),
        Err(error) if error.code == ErrorCode::Internal
    ));
    assert!(admission.resuming.contains(&(call, task)));
    assert!(!admission.holding.contains(&task));
    admission.drop_aborted(stray);
    assert_eq!(
        plan(&mut admission, &tree),
        [Admitted::Resumed(call)],
        "the failed pass reached the stray spawn after admitting the resumption"
    );
}
