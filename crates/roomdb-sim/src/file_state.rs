use crate::Op;

#[derive(Debug, Clone, Default)]
pub(crate) struct FileState {
    /// Contents as of the last successful sync.
    pub(crate) durable: Vec<u8>,
    /// Operations issued since the last sync, in order.
    pub(crate) pending: Vec<Op>,
    /// What reads see right now: `durable` with `pending` applied.
    pub(crate) live: Vec<u8>,
}

impl FileState {
    pub(crate) fn apply(data: &mut Vec<u8>, op: &Op) {
        match op {
            Op::Write {
                offset,
                data: bytes,
            } => {
                if bytes.is_empty() {
                    return;
                }
                let end = *offset as usize + bytes.len();
                if data.len() < end {
                    data.resize(end, 0);
                }
                data[*offset as usize..end].copy_from_slice(bytes);
            }
            Op::SetLen(len) => data.resize(*len as usize, 0),
        }
    }
}
