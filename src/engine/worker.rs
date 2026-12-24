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

    /// Queue `f` and wait for its result.
    pub async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut RqmdStore, &Runtime) -> T + Send + 'static,
    ) -> anyhow::Result<T> {
        let (tx, rx) = oneshot::channel();
        let task: Task = Box::new(move |store, rt| {
            let _ = tx.send(f(store, rt));
        });
        let gone = || format!("{} thread gone", self.name);
        self.tasks.send(task).ok().with_context(gone)?;
        rx.await.with_context(gone)
    }
}
