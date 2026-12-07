//! Streaming SHA-256 for file revisions and durable execution graph references.
use ring::digest::{Context, SHA256};
use std::io::{self, Write};

pub(super) struct Sha256(Context);

impl Default for Sha256 {
    fn default() -> Self {
        Self(Context::new(&SHA256))
    }
}
impl Write for Sha256 {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.update(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Sha256 {
    pub(super) fn finish(self) -> [u8; 32] {
        self.0
            .finish()
            .as_ref()
            .try_into()
            .expect("SHA-256 produces 32 bytes")
    }
}
pub(super) fn json_hash(value: &impl serde::Serialize) -> io::Result<String> {
    let mut hash = Sha256::default();
    serde_json::to_writer(&mut hash, value)?;
    Ok(hash.finish().iter().map(|b| format!("{b:02x}")).collect())
}
