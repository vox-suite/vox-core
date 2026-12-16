use super::{ConnectionService, Provider, Result, meeting_access::MeetingView};
use crate::{
    activity::Activity,
    tasks::{Task, effort::Evidence},
};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;
use vox_connections::{ReadRecords, RecordQuery, providers::devrev};

impl ConnectionService {
    pub fn watch_task_effort(self: &Arc<Self>) {
        if self.task_agent.is_none() {
            return;
        }
        let mut events = self.storage.activity.subscribe();
        let service = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) if matches!(&event.activity,Activity::CanvasActivity{from,operation:"storage.write",..} if from==crate::tasks::MODULE) =>
                    {
                        let Some(service) = service.upgrade() else {
                            break;
                        };
                        service.schedule_effort(event.tenant);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
        });
    }

    pub fn schedule_effort(self: &Arc<Self>, tenant: Uuid) {
        if self.task_agent.is_none() || !self.estimating.lock().unwrap().insert(tenant) {
            return;
        }
        let service = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            // A second pass covers tasks committed while the first batch was in flight.
            for _ in 0..2 {
                match service.estimate_tasks(tenant).await {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => {
                        tracing::warn!("Task effort estimation unavailable");
                        break;
                    }
                }
            }
            service.estimating.lock().unwrap().remove(&tenant);
        });
    }

    async fn estimate_tasks(&self, tenant: Uuid) -> Result<usize> {
        let Some(agent) = self.task_agent.as_deref() else {
            return Ok(0);
        };
        let mut tasks = self.tasks().list(tenant).await?;
        if !tasks.iter().any(Task::needs_estimate) {
            return Ok(0);
        }
        let summary = self.meeting_access(tenant).await?.summary;
        tasks.retain(|task| summary || task.meeting_id.is_none());
        if !tasks.iter().any(Task::needs_estimate) {
            return Ok(0);
        }
        let mut evidence = Vec::new();
        if summary {
            let mut excerpts = std::collections::HashMap::new();
            for task in tasks
                .iter()
                .filter(|t| t.needs_estimate() && t.meeting_id.is_some())
                .take(20)
            {
                let id = task.meeting_id.unwrap();
                if let std::collections::hash_map::Entry::Vacant(slot) = excerpts.entry(id)
                    && let Ok(summary) = self
                        .meeting_excerpt(tenant, Some(id), MeetingView::Summary)
                        .await
                {
                    slot.insert(summary.text().chars().take(2400).collect::<String>());
                }
                if let Some(text) = excerpts.get(&id) {
                    evidence.push(Evidence {
                        origin: "Meeting summary",
                        text: text.clone(),
                        linked: Some(task.id),
                    });
                }
            }
        }
        if let Ok(work) = self.effort_work(tenant).await {
            evidence.extend(work)
        }
        Ok(self
            .tasks()
            .estimate(tenant, agent, &tasks, &evidence)
            .await?)
    }

    async fn effort_work(&self, tenant: Uuid) -> Result<Vec<Evidence>> {
        let mut sources = Vec::new();
        if self
            .connector_contracts(tenant)
            .await?
            .get(devrev::MODULE)
            .is_some_and(|c| !c.sync_to_database)
        {
            return Ok(sources);
        }
        let read = Provider::DevRev
            .spec()
            .named_function::<ReadRecords>("get_assigned_work")?;
        for account in self
            .list_accounts(tenant)
            .await?
            .into_iter()
            .filter(|a| a.provider == Provider::DevRev)
        {
            let scope = self
                .connector_scope(tenant, Provider::DevRev, account.instance_id)
                .await?;
            let page = read
                .invoke(
                    &scope,
                    &RecordQuery {
                        instance_id: account.instance_id,
                        record_id: None,
                        cursor: None,
                        limit: Some(50),
                    },
                )
                .await?;
            for record in page.page.records {
                let text = ["display_id", "title", "description"]
                    .iter()
                    .filter_map(|k| record.data.get(*k)?.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                sources.push(Evidence {
                    origin: "DevRev",
                    text: text.chars().take(900).collect(),
                    linked: None,
                });
            }
        }
        Ok(sources)
    }
}
