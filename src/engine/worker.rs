//! Threads that own an rqmd store each.
//!
//! `RqmdStore` wraps a SQLite connection: it is `Send` but not `Sync`, so a
//! future that borrows it can't run on the HTTP runtime. Every store lives on
//! a thread of its own instead, which also keeps blocking SQLite and llama.cpp
//! work off that runtime.

use std::sync::mpsc;
use std::thread;

use anyhow::Context;
use rqmd_core::RqmdStore;
use tokio::runtime::Runtime;
use tokio::sync::oneshot;

type Task = Box<dyn FnOnce(&mut RqmdStore, &Runtime) + Send>;

/// A thread that owns a store and runs tasks on it one at a time, in order,
/// until every clone of the handle is dropped.
#[derive(Clone)]
pub struct StoreThread {
    name: &'static str,
    tasks: mpsc::Sender<Task>,
}

impl StoreThread {
    pub fn spawn(name: &'static str, mut store: RqmdStore) -> anyhow::Result<StoreThread> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (tasks, rx) = mpsc::channel::<Task>();
        thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                while let Ok(task) = rx.recv() {
                    task(&mut store, &rt);
                }
                rt.block_on(store.close());
            })
            .with_context(|| format!("spawning {name} thread"))?;
        Ok(StoreThread { name, tasks })
    }

    /// Queue `f` and wait for its result. `f` doesn't run if this future is
    /// dropped (the client hung up) before its turn; once started, it finishes.
    pub async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut RqmdStore, &Runtime) -> T + Send + 'static,
    ) -> anyhow::Result<T> {
        let (tx, rx) = oneshot::channel();
        let task: Task = Box::new(move |store, rt| {
            if !tx.is_closed() {
                let _ = tx.send(f(store, rt));
            }
        });
        let gone = || format!("{} thread gone", self.name);
        self.tasks.send(task).ok().with_context(gone)?;
        rx.await.with_context(gone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tasks_nobody_waits_for_are_skipped() {
        let dir = std::env::temp_dir().join(format!("mademind-worker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = RqmdStore::open(rqmd_core::RqmdStoreOptions {
            db_path: dir.join("index.sqlite"),
            config_path: None,
            config: None,
        });
        let worker = StoreThread::spawn("test", store.unwrap()).unwrap();
        let (release, blocked) = mpsc::channel::<()>();
        let (ran, runs) = mpsc::channel();
        let task = |name: &'static str| {
            let ran = ran.clone();
            worker.run(move |_, _| ran.send(name).unwrap())
        };
        let busy = worker.run(move |_, _| blocked.recv().unwrap());
        // Polled in this order: all three are queued when the second is dropped.
        let mut dropped = Box::pin(task("dropped"));
        tokio::pin!(busy);
        let kept = task("kept");
        tokio::pin!(kept);
        assert!(pending(&mut busy).await);
        assert!(pending(&mut dropped).await);
        assert!(pending(&mut kept).await);
        drop(dropped);
        release.send(()).unwrap();
        kept.await.unwrap();
        assert_eq!(runs.try_iter().collect::<Vec<_>>(), ["kept"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Poll once; true if there is no result yet.
    async fn pending<F: std::future::Future + Unpin>(f: &mut F) -> bool {
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::pin::Pin::new(&mut *f).poll(cx).is_pending())
        })
        .await
    }
}
