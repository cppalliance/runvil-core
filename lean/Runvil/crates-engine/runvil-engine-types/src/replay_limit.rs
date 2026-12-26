//! Optional long-running reproducer. Uses the public emitter from zero,
//! retains only the last key and never changes the counter directly.
use runvil_engine_types::emitter::{Emitter, EventSink};

fn main() {
    let emitter = Emitter::root(EventSink::default(), false);
    for expected in 0..u32::MAX {
        let key = emitter.stamp_effect();
        assert_eq!(key.seq, expected);
        if expected % 500_000_000 == 0 {
            println!("Checked through sequence {expected}");
        }
    }
    let last = emitter.stamp_effect();
    let next = emitter.stamp_effect();
    println!("Item 4294967296 = {last:?}");
    println!("Item 4294967297 = {next:?}");
    println!("Same replay key = {}", last == next);
}
