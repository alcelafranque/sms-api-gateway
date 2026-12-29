//! Supervision of the tasks that `serve` runs until shutdown.

use std::collections::HashMap;
use std::time::Duration;

use tokio::task::{self, JoinError, JoinSet};
use tokio_util::sync::CancellationToken;

/// The HTTP servers and background workers of `serve`, each named for the
/// logs. None of them is expected to end before shutdown.
#[derive(Default)]
pub struct Tasks {
    set: JoinSet<()>,
    names: HashMap<task::Id, &'static str>,
}

impl Tasks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn<F>(&mut self, name: &'static str, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let id = self.set.spawn(task).id();
        self.names.insert(id, name);
    }

    /// Runs until `stop` completes (a requested shutdown) or a task ends,
    /// then cancels `shutdown` and waits up to `grace` for every task to
    /// end, aborting those still running after that.
    ///
    /// A task that ends before shutdown is requested has failed, whether it
    /// panicked or returned: it is logged at `error` level with its name,
    /// and the error returned names it, so that the process exits with a
    /// failure status and gets restarted. Otherwise returns `Ok`.
    pub async fn supervise(
        mut self,
        stop: impl Future<Output = ()>,
        shutdown: &CancellationToken,
        grace: Duration,
    ) -> anyhow::Result<()> {
        let failure = tokio::select! {
            () = stop => {
                tracing::info!("shutdown requested");
                None
            }
            Some(ended) = self.set.join_next_with_id() => {
                let (name, error) = self.ended(ended);
                Some(match error {
                    Some(e) => {
                        tracing::error!(task = name, error = %e, "task failed, shutting down");
                        anyhow::Error::new(e).context(format!("{name} stopped unexpectedly"))
                    }
                    None => {
                        tracing::error!(task = name, "task stopped unexpectedly, shutting down");
                        anyhow::anyhow!("{name} stopped unexpectedly")
                    }
                })
            }
        };
        shutdown.cancel();

        let drain = async {
            while let Some(ended) = self.set.join_next_with_id().await {
                if let (name, Some(e)) = self.ended(ended) {
                    tracing::error!(task = name, error = %e, "task failed during shutdown");
                }
            }
        };
        if tokio::time::timeout(grace, drain).await.is_err() {
            let remaining: Vec<_> = self.names.values().collect();
            tracing::warn!(
                ?remaining,
                "shutdown grace period elapsed, aborting remaining tasks"
            );
            self.set.abort_all();
        }
        failure.map_or(Ok(()), Err)
    }

    /// The name of a task that ended, and its error if it did not return.
    fn ended(
        &mut self,
        ended: Result<(task::Id, ()), JoinError>,
    ) -> (&'static str, Option<JoinError>) {
        let (id, error) = match ended {
            Ok((id, ())) => (id, None),
            Err(e) => (e.id(), Some(e)),
        };
        (self.names.remove(&id).unwrap_or("unnamed task"), error)
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use tokio::sync::{mpsc, oneshot};

    use super::*;

    /// Upper bound for events that should happen within a few seconds.
    const PATIENCE: Duration = Duration::from_secs(30);

    /// A task that runs until shutdown, takes a moment to finish its work,
    /// then reports that it stopped.
    fn worker(
        name: &'static str,
        shutdown: &CancellationToken,
        stopped: &mpsc::UnboundedSender<&'static str>,
    ) -> impl Future<Output = ()> + use<> {
        let (shutdown, stopped) = (shutdown.clone(), stopped.clone());
        async move {
            shutdown.cancelled().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
            stopped.send(name).unwrap();
        }
    }

    #[tokio::test]
    async fn a_task_ending_early_shuts_the_others_down_and_fails() {
        for panics in [true, false] {
            let shutdown = CancellationToken::new();
            let (stopped_tx, mut stopped) = mpsc::unbounded_channel();
            let mut tasks = Tasks::new();
            tasks.spawn("worker", worker("worker", &shutdown, &stopped_tx));
            // Panics, or returns as if its loop had ended.
            tasks.spawn("faulty", async move {
                if panics {
                    panic!("faulty task");
                }
            });
            let err = tasks
                .supervise(pending(), &shutdown, PATIENCE)
                .await
                .unwrap_err();
            assert!(
                format!("{err:#}").starts_with("faulty stopped unexpectedly"),
                "{err:#}"
            );
            assert!(shutdown.is_cancelled());
            assert_eq!(stopped.try_recv(), Ok("worker"));
        }
    }

    #[tokio::test]
    async fn requested_shutdown_waits_for_every_task_and_succeeds() {
        let shutdown = CancellationToken::new();
        let (stopped_tx, mut stopped) = mpsc::unbounded_channel();
        let mut tasks = Tasks::new();
        for name in ["server", "worker"] {
            tasks.spawn(name, worker(name, &shutdown, &stopped_tx));
        }
        tasks
            .supervise(async {}, &shutdown, PATIENCE)
            .await
            .unwrap();
        let mut names = vec![stopped.try_recv().unwrap(), stopped.try_recv().unwrap()];
        names.sort();
        assert_eq!(names, ["server", "worker"]);
    }

    #[tokio::test]
    async fn tasks_still_running_after_the_grace_period_are_aborted() {
        let shutdown = CancellationToken::new();
        let (alive, dropped) = oneshot::channel::<()>();
        let mut tasks = Tasks::new();
        tasks.spawn("stuck", async move {
            let _alive = alive;
            pending::<()>().await;
        });
        tasks
            .supervise(async {}, &shutdown, Duration::from_millis(50))
            .await
            .unwrap();
        tokio::time::timeout(PATIENCE, dropped)
            .await
            .expect("task still running")
            .unwrap_err();
    }
}
