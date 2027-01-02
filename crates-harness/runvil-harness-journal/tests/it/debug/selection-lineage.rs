//! Each live handoff adds one model snapshot at its own replay boundary.

use runvil_harness::harness::Control;
use runvil_harness_journal::{Session, StoredRecord};
use runvil_types::ModelBindingOptions;

use super::*;

type Profile = (&'static str, u32, &'static str);
const A: Profile = ("alpha", 8192, "low");
const B: Profile = ("bravo", 16384, "medium");
const C: Profile = ("charlie", 32768, "high");

fn live(session: &Session, (name, window, effort): Profile) -> (RunSetup, Arc<ProfileBroker>) {
    let mut broker = ProfileBroker::new(2048);
    let info = &mut Arc::get_mut(&mut broker).unwrap().info;
    info.id = id(name);
    info.context = NonZeroU32::new(window);
    info.effort_levels.insert(1, "medium".into());
    let setup = session
        .setup(broker.clone(), Arc::new(FixedTimer))
        .role_model_with_options(
            ModelRole::default_role(),
            id(name),
            ModelBindingOptions::new().with_effort(effort),
        );
    (setup, broker)
}

fn assert_switches(setup: &RunSetup, expected: &[(usize, Profile)]) {
    assert_eq!(setup.controls.len(), expected.len());
    for ((point, control), &(cut, (name, window, effort))) in setup.controls.iter().zip(expected) {
        let Control::Catalog(catalog, selection) = control else {
            panic!("expected a catalog switch, got {control:?}");
        };
        assert_eq!(point.after, u64::try_from(cut).unwrap());
        assert_eq!(catalog.models()[0].id, id(name));
        assert_eq!(catalog.models()[0].context, NonZeroU32::new(window));
        assert_eq!(selection.selected_model, Some(id(name)));
        let role = selection.roles[&ModelRole::default_role()]
            .as_scalar()
            .unwrap();
        assert_eq!(role.id, id(name));
        assert_eq!(role.options, ModelBindingOptions::new().with_effort(effort));
    }
}

#[tokio::test]
async fn live_forks_replay_model_switches_in_lineage_order() {
    let source = REVIEW_HEADER.to_owned()
        + "var.draft = models.current().context .. ':' .. models.infer('draft')\n```\n\n\
           ## Review\n\n```lua\n\
           local revision = models.infer('revise')\n\
           local window = models.current().context\n\
           local check = models.infer('check')\n\
           var.review = window .. ':' .. revision .. ':' .. check\n```\n\n\
           ## Finish\n\n```lua\n\
           local last = models.current().context .. ':' .. models.infer('finish')\n\
           return var.draft .. '|' .. var.review .. '|' .. last\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let run = async |setup, expected: &str, counts, calls: &[Profile]| {
        let report = program("roles.md", &source, setup).run().await.unwrap();
        assert_eq!(report.result.unwrap(), expected);
        let usage = journal.usage_report(report.run_id, None, None).unwrap();
        assert_eq!((usage.replayed_calls, usage.live_calls), counts);
        let rows = journal.stored_records(report.run_id).unwrap();
        let mut attempts = rows
            .iter()
            .filter_map(|row| row.answer.as_ref()?.get("attribution"));
        for &(name, _, effort) in calls {
            let attempt = attempts.next().unwrap();
            assert_eq!(attempt["role"], "default");
            assert_eq!(attempt["requested_model"], name);
            assert_eq!(attempt["status"], "answered");
            assert_eq!(attempt["effective"]["effort"], effort);
        }
        assert!(attempts.next().is_none());
        (report.run_id, rows)
    };
    let answer = |rows: &[StoredRecord], index| {
        rows.iter()
            .enumerate()
            .filter(|(_, row)| row.record.payload.pointer("/Chat/Ok").is_some())
            .nth(index)
            .unwrap()
            .0
    };
    let fork = |parent, cut| journal.fork(parent, ForkPoint::Record(cut), None).unwrap();

    let initial = "8192:low|8192:low:low|8192:low";
    let (setup, alpha) = live(&journal.start(launch()), A);
    let (root, original) = run(setup, initial, (0, 4), &[A; 4]).await;
    assert_eq!(alpha.dispatched.load(Ordering::SeqCst), 4);

    // A issued the revision. B answers it and supplies the window read in Review.
    let revise = answer(&original, 1);
    let (setup, bravo) = live(&fork(root, revise), B);
    assert!(setup.controls.is_empty());
    let middle = "8192:low|16384:medium:medium|16384:medium";
    let (child, revised) = run(setup, middle, (1, 3), &[A, B, B, B]).await;
    assert_eq!(revised[..revise], original[..revise]);
    assert_eq!(bravo.dispatched.load(Ordering::SeqCst), 3);

    // Review keeps B's window even though C answers both the check and Finish.
    let check = answer(&revised, 2);
    assert!(revise < check);
    let (setup, charlie) = live(&fork(child, check), C);
    assert_switches(&setup, &[(revise, B)]);
    let result = "8192:low|16384:medium:high|32768:high";
    let (grandchild, finished) = run(setup, result, (2, 2), &[A, B, C, C]).await;
    assert_eq!(finished[..check], revised[..check]);
    assert_eq!(answer(&finished, 2), check);
    assert_eq!(
        finished[check].record.effect_id,
        revised[check].record.effect_id
    );
    assert_eq!(charlie.dispatched.load(Ordering::SeqCst), 2);

    let offline = journal
        .fork(grandchild, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let setup = offline.setup_offline(Error::unavailable(), Arc::new(FixedTimer));
    assert_switches(&setup, &[(revise, B), (check, C)]);
    let (_, replayed) = run(setup, result, (4, 0), &[A, B, C, C]).await;
    assert_eq!(replayed, finished);

    // A cut exactly at B's switch excludes that switch and every later one.
    let (setup, retry) = live(&fork(grandchild, revise), A);
    assert!(setup.controls.is_empty());
    let (_, recut) = run(setup, initial, (1, 3), &[A; 4]).await;
    assert_eq!(recut[..revise], original[..revise]);
    assert_eq!(retry.dispatched.load(Ordering::SeqCst), 3);
}
