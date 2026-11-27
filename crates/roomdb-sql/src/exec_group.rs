//! Grouping for a grouped SELECT: the input rows are split into groups by their key values, and each
//! group becomes one row of keys followed by aggregate results.
//!
//! Groups come out in key order, the order of the key encoding, so the output is deterministic. A
//! NULL key forms one group, because NULL encodes to one value. With no GROUP BY, there is one group
//! over all the input rows, and that group exists even when there are no rows.

use std::collections::BTreeMap;

use crate::accumulator::Accumulator;
use crate::bound_grouping::BoundGrouping;
use crate::eval::eval;
use crate::exec_error::ExecResult;
use crate::key_codec::encode_key_values;
use crate::value::Value;

/// One group under construction: its key values, and one accumulator per aggregate.
type GroupState = (Vec<Value>, Vec<Accumulator>);

/// Splits the input rows into groups and returns one row per group: the key values, then the
/// aggregate results.
pub(crate) fn group_rows(
    rows: &[Vec<Value>],
    grouping: &BoundGrouping,
) -> ExecResult<Vec<Vec<Value>>> {
    let mut groups: BTreeMap<Vec<u8>, GroupState> = BTreeMap::new();
    if grouping.keys.is_empty() {
        groups.insert(Vec::new(), (Vec::new(), accumulators(grouping)));
    }
    for row in rows {
        let key_values = grouping
            .keys
            .iter()
            .map(|key| eval(key, row))
            .collect::<Result<Vec<_>, _>>()?;
        let encoded = encode_key_values(&key_values);
        let (_, states) = groups
            .entry(encoded)
            .or_insert_with(|| (key_values, accumulators(grouping)));
        for (accumulator, aggregate) in states.iter_mut().zip(&grouping.aggregates) {
            match &aggregate.arg {
                None => accumulator.add_row(),
                Some(arg) => accumulator.add(&eval(arg, row)?)?,
            }
        }
    }
    groups
        .into_values()
        .map(|(mut values, states)| -> ExecResult<Vec<Value>> {
            for state in states {
                values.push(state.finish()?);
            }
            Ok(values)
        })
        .collect()
}

/// One fresh accumulator per aggregate of the grouping.
fn accumulators(grouping: &BoundGrouping) -> Vec<Accumulator> {
    grouping
        .aggregates
        .iter()
        .map(|aggregate| Accumulator::new(aggregate.func, aggregate.distinct))
        .collect()
}
