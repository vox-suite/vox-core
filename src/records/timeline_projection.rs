use super::*;

impl ScopedStorage {
    /// Withdraw a projected Timeline row without applying a permanent user deletion.
    pub(crate) async fn withdraw_timeline_projection(
        &self,
        provider_key: String,
        source_revision: i64,
    ) -> Result<()> {
        if self.module != crate::timeline::MODULE {
            return Err(StorageError::Denied);
        }
        let mut store = self
            .resource(crate::timeline::RESOURCE, Operation::Write)
            .await?;
        let current = store
            .find(Expr::col(Alias::new("provider_key")).eq(provider_key))
            .await?;
        if let Some(current) = current
            && !current.deleted
            && current
                .provider_revision
                .is_some_and(|revision| revision <= source_revision)
        {
            let mut data = current.record.data.clone();
            data.insert("source_withdrawn".into(), true.into());
            store
                .mutate(&current, Some(&data), Some(source_revision), false)
                .await?;
        }
        store.commit_write().await
    }
}
