//! Optional long-running reproducer. Uses the public emitter from zero,
//! retains only the last key and never changes the counter directly.
use runvil_engine_types::emitter::{Emitter, EventSink};

fn main() {
    let sink = EventSink::default();
    let emitter = Emitter::root(sink.clone(), false);
    for expected in 0..u32::MAX {
        let key = emitter.stamp_effect().expect("ordinary position available");
        assert_eq!(key.seq, expected);
        if expected % 500_000_000 == 0 {
            println!("Checked through sequence {expected}");
        }
    }
    assert!(emitter.stamp_effect().is_none());
    assert!(emitter.stamp_effect().is_none());
    let events = sink.take();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        events[0],
        runvil_engine_types::event::Event::RunFailed { .. }
    ));
    assert_eq!(events[0].provenance().seq, u32::MAX);
    println!("One final failure at sequence {}. No duplicate.", u32::MAX);
}
