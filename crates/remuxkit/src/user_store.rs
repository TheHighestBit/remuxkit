use remuxkit_core::store::{Store, StoreError};

/// What `work` gives of the user's store, done on a blocking thread, or a
/// sentence that says why the store could not be read or changed
pub async fn in_the_store<T: Send + 'static>(
    work: impl FnOnce(&Store) -> Result<T, StoreError> + Send + 'static,
) -> Result<T, String> {
    let done = tokio::task::spawn_blocking(move || work(&Store::open()?)).await;

    match done {
        Ok(held) => held.map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    }
}
