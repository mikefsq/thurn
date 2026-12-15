/// Propagate OS randomness failures to the operation that needs the bytes.
pub(crate) fn fill(bytes: &mut [u8]) -> std::io::Result<()> {
    getrandom::fill(bytes)?;
    Ok(())
}
