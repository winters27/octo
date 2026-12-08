//! A stand-in for the library's known replacements: records what a caller begins, whether the
//! new file was already there, and how the caller settles, for the pool and library action
//! tests.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use futures::future::BoxFuture;
use parking_lot::Mutex;

use super::{KnownReplace, KnownReplacements, KnownSettle};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settle {
    Landed,
    Failed,
}

#[derive(Default)]
pub struct Told {
    begun: Mutex<Vec<(Vec<PathBuf>, PathBuf)>>,
    there_at_begin: Mutex<Vec<bool>>,
    settled: Mutex<Vec<(PathBuf, Settle)>>,
}

impl Told {
    /// Every begin: the replaced paths and the new path, in call order.
    pub fn begun(&self) -> Vec<(Vec<PathBuf>, PathBuf)> {
        self.begun.lock().clone()
    }

    /// For every begin, whether something was at the new path already.
    pub fn there_at_begin(&self) -> Vec<bool> {
        self.there_at_begin.lock().clone()
    }

    /// Every settle: the new path and how it was settled, in call order.
    pub fn settled(&self) -> Vec<(PathBuf, Settle)> {
        self.settled.lock().clone()
    }
}

pub struct FakeKnown {
    told: Arc<Told>,
    block_target: bool,
}

impl FakeKnown {
    pub fn new(told: Arc<Told>) -> FakeKnown {
        FakeKnown {
            told,
            block_target: false,
        }
    }

    /// Puts a folder with a file in it where the new file is to land, so the caller's file
    /// operation fails after the record.
    pub fn blocking(told: Arc<Told>) -> FakeKnown {
        FakeKnown {
            told,
            block_target: true,
        }
    }
}

#[async_trait]
impl KnownReplacements for FakeKnown {
    async fn begin(&self, olds: &[PathBuf], new: &Path) -> Option<KnownReplace> {
        self.told
            .there_at_begin
            .lock()
            .push(std::fs::symlink_metadata(new).is_ok());
        self.told.begun.lock().push((olds.to_vec(), new.to_path_buf()));
        if self.block_target {
            std::fs::create_dir_all(new).expect("a folder in the way");
            std::fs::write(new.join("in the way"), b"x").expect("a file in the folder");
        }
        Some(KnownReplace::new(Box::new(FakeSettle {
            told: Arc::clone(&self.told),
            new: new.to_path_buf(),
        })))
    }
}

struct FakeSettle {
    told: Arc<Told>,
    new: PathBuf,
}

impl KnownSettle for FakeSettle {
    fn landed(self: Box<Self>) -> BoxFuture<'static, ()> {
        let FakeSettle { told, new } = *self;
        async move {
            told.settled.lock().push((new, Settle::Landed));
        }
        .boxed()
    }

    fn failed(self: Box<Self>) -> BoxFuture<'static, ()> {
        let FakeSettle { told, new } = *self;
        async move {
            told.settled.lock().push((new, Settle::Failed));
        }
        .boxed()
    }
}
