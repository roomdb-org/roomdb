//! Loom model test for `Coord`: a reader's pin held across a checkpoint.
//!
//! The checkpoint refuses while a reader's read word is below its log position. Only then does it
//! raise the data-written word and flush. A pin is refused when the data-written word is above its
//! snapshot. So a snapshot that is still pinned when the checkpoint flushes above it must never
//! have been accepted. A pin that ends before the checkpoint scans is not held, so it cannot block
//! the flush. The reader therefore keeps its handle until after the checkpoint.
//!
//! Run with `RUSTFLAGS="--cfg loom" LOOM_MAX_PREEMPTIONS=3 cargo test -p roomdb-storage --release
//! --lib loom_tests`. Without `--cfg loom` this file compiles to nothing.

use std::sync::Arc as StdArc;

use loom::sync::atomic::{AtomicBool, Ordering::SeqCst};
use loom::sync::{Arc, Mutex};
use loom::thread;
use roomdb_sim::SimVfs;

use super::Coord;
use crate::loom_region::LoomRegion;
use crate::loom_word::LoomWord;

const PATH: &str = "db";
/// Words in a region of the coordination file's length.
const WORDS: usize = 4096 / 8;
/// The log position of the commit the checkpoint writes up to.
const AT: u64 = 20;
/// The stable and safe LSN before that commit.
const BEFORE: u64 = 10;

fn words() -> StdArc<Vec<LoomWord>> {
    StdArc::new((0..WORDS).map(|_| LoomWord::new()).collect())
}

#[test]
fn held_pin_below_a_flushed_checkpoint_is_impossible() {
    loom::model(|| {
        let vfs = SimVfs::new();
        let words = words();
        let region = |words: &StdArc<Vec<LoomWord>>| -> Box<dyn roomdb_common::SharedRegion> {
            Box::new(LoomRegion::new(StdArc::clone(words)))
        };
        let writer = Coord::attach_region(&vfs, PATH, region(&words), u64::MAX).unwrap();
        let reader = Coord::attach_reader_region(&vfs, PATH, region(&words)).unwrap();
        writer.set_stable(BEFORE);
        writer.set_safe(BEFORE);

        let writer = Arc::new(Mutex::new(writer));
        let flushed = Arc::new(AtomicBool::new(false));

        // The commit publishes the new stable and safe LSN, as `BTree` does under its lock.
        let commit = {
            let writer = Arc::clone(&writer);
            thread::spawn(move || {
                let w = writer.lock().unwrap();
                w.set_stable(AT);
                w.set_safe(AT);
            })
        };
        // The checkpoint, as `BTree::checkpoint` does under its lock: gate, raise, then flush.
        let checkpoint = {
            let writer = Arc::clone(&writer);
            let flushed = Arc::clone(&flushed);
            thread::spawn(move || {
                let mut w = writer.lock().unwrap();
                if w.read_horizon().unwrap() >= AT {
                    w.note_data_written(AT);
                    flushed.store(true, SeqCst);
                }
            })
        };
        // A reader in another process pins a snapshot without the lock. It keeps the pin, and
        // its handle, until the checkpoint has finished.
        let reader_thread = thread::spawn(move || {
            let snapshot = reader.pin_safe(None, 0).ok();
            (reader, snapshot)
        });

        commit.join().unwrap();
        checkpoint.join().unwrap();
        let (reader, snapshot) = reader_thread.join().unwrap();

        let flushed = flushed.load(SeqCst);
        assert!(
            !(flushed && snapshot.is_some_and(|s| s < AT)),
            "a pin at {snapshot:?} is still held while the checkpoint flushed up to {AT}"
        );
        drop(reader);
    });
}
