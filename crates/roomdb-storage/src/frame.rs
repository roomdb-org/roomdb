#[derive(Debug)]
pub(crate) struct Frame {
    pub(crate) image: Vec<u8>,
    pub(crate) dirty: bool,
}
