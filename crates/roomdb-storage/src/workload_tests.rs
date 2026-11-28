use proptest::prelude::*;

use super::*;

fn run(seed: u64, levels: Vec<Isolation>) -> History {
    Workload {
        seed,
        keys: 5,
        transactions: 30,
        concurrent: 4,
        levels,
    }
    .run()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    /// Serializable transactions alone form no cycle.
    #[test]
    fn serializable_histories_have_no_cycle(seed in any::<u64>()) {
        prop_assert_eq!(run(seed, vec![Isolation::Serializable]).check(), Ok(()));
    }

    /// Snapshot transactions alone have no cycle of write dependencies and no single
    /// anti-dependency. Write skew may still occur.
    #[test]
    fn snapshot_histories_have_no_single_anti_dependency(seed in any::<u64>()) {
        prop_assert_eq!(run(seed, vec![Isolation::Snapshot]).check(), Ok(()));
    }

    /// Read-committed transactions alone have no cycle of write dependencies.
    #[test]
    fn read_committed_histories_have_no_write_cycle(seed in any::<u64>()) {
        prop_assert_eq!(run(seed, vec![Isolation::ReadCommitted]).check(), Ok(()));
    }

    /// All three levels mixed: each level's own promise holds for its transactions.
    #[test]
    fn mixed_level_histories_keep_each_levels_promise(seed in any::<u64>()) {
        let levels = vec![
            Isolation::Serializable,
            Isolation::Snapshot,
            Isolation::ReadCommitted,
        ];
        prop_assert_eq!(run(seed, levels).check(), Ok(()));
    }
}
