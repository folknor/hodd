/// Folds an error that is `Debug` but not `std::error::Error` into `anyhow`.
pub(crate) fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> anyhow::Result<T> {
    result.map_err(|e| anyhow::anyhow!("{e:?}"))
}
