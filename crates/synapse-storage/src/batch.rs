use std::{
    sync::{Arc, mpsc, mpsc::Sender},
    thread,
    thread::JoinHandle,
    time::Duration,
};

use rocksdb::{DB, WriteBatch, WriteOptions};

use crate::{StorageError, StorageResult, cf, chain};

pub const FLUSH_INTERVAL: Duration = Duration::from_millis(100);
const STORAGE_WRITE_BATCH_FLUSHES_TOTAL: &str = "storage_write_batch_flushes_total";

pub struct Batcher {
    sender: Sender<Command>,
    worker: Option<JoinHandle<()>>,
}

impl Batcher {
    pub fn spawn(db: Arc<DB>) -> Self {
        let (sender, receiver) = mpsc::channel();
        let worker = thread::spawn(move || {
            Worker {
                db,
                receiver,
                chain_head: None,
            }
            .run();
        });
        Self {
            sender,
            worker: Some(worker),
        }
    }

    pub fn put_batch(&self, cf_name: &str, kvs: Vec<(Vec<u8>, Vec<u8>)>) -> StorageResult<()> {
        let (reply, wait) = mpsc::sync_channel(1);
        self.sender
            .send(Command::Write {
                cf_name: cf_name.to_owned(),
                kvs,
                reply,
            })
            .map_err(|error| write_failed(cf_name, error.to_string()))?;
        wait.recv()
            .map_err(|error| write_failed(cf_name, error.to_string()))?
    }

    pub fn delete_batch(&self, cf_name: &str, keys: Vec<Vec<u8>>) -> StorageResult<()> {
        let (reply, wait) = mpsc::sync_channel(1);
        self.sender
            .send(Command::Delete {
                cf_name: cf_name.to_owned(),
                keys,
                reply,
            })
            .map_err(|error| write_failed(cf_name, error.to_string()))?;
        wait.recv()
            .map_err(|error| write_failed(cf_name, error.to_string()))?
    }

    pub fn flush(&self) -> StorageResult<()> {
        let (reply, wait) = mpsc::sync_channel(1);
        self.sender
            .send(Command::Flush { reply })
            .map_err(|error| write_failed("batcher", error.to_string()))?;
        wait.recv()
            .map_err(|error| write_failed("batcher", error.to_string()))?
    }
}

impl Drop for Batcher {
    fn drop(&mut self) {
        let (reply, wait) = mpsc::sync_channel(1);
        let _ = self.sender.send(Command::Shutdown { reply });
        let _ = wait.recv_timeout(FLUSH_INTERVAL.saturating_mul(2));
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

enum Command {
    Write {
        cf_name: String,
        kvs: Vec<(Vec<u8>, Vec<u8>)>,
        reply: mpsc::SyncSender<StorageResult<()>>,
    },
    Delete {
        cf_name: String,
        keys: Vec<Vec<u8>>,
        reply: mpsc::SyncSender<StorageResult<()>>,
    },
    Flush {
        reply: mpsc::SyncSender<StorageResult<()>>,
    },
    Shutdown {
        reply: mpsc::SyncSender<StorageResult<()>>,
    },
}

struct Worker {
    db: Arc<DB>,
    receiver: mpsc::Receiver<Command>,
    /// Newest action log link; read from disk on first use.
    chain_head: Option<chain::Head>,
}

impl Worker {
    fn run(mut self) {
        loop {
            match self.receiver.recv() {
                Ok(Command::Write {
                    cf_name,
                    kvs,
                    reply,
                }) => {
                    let rows = kvs.into_iter().map(|(key, value)| (key, Some(value)));
                    let _ = reply.send(self.write(&cf_name, rows.collect()));
                }
                Ok(Command::Delete {
                    cf_name,
                    keys,
                    reply,
                }) => {
                    let rows = keys.into_iter().map(|key| (key, None));
                    let _ = reply.send(self.write(&cf_name, rows.collect()));
                }
                Ok(Command::Flush { reply }) => {
                    let result = sync_wal(&self.db, "explicit");
                    let _ = reply.send(result);
                }
                Ok(Command::Shutdown { reply }) => {
                    let result = sync_wal(&self.db, "shutdown");
                    let _ = reply.send(result);
                    break;
                }
                Err(_disconnected) => {
                    if let Err(error) = sync_wal(&self.db, "disconnected") {
                        tracing::warn!(
                            error = %error,
                            "storage batcher final WAL sync failed after command channel disconnected"
                        );
                    }
                    break;
                }
            }
        }
    }
}

impl Worker {
    /// Writes rows, or deletes those without a value, in one durable batch.
    fn write(&mut self, cf_name: &str, rows: Vec<(Vec<u8>, Option<Vec<u8>>)>) -> StorageResult<()> {
        if rows.is_empty() {
            return sync_wal(&self.db, "write");
        }
        let cf = self.db.cf_handle(cf_name).ok_or_else(|| {
            write_failed(
                cf_name,
                "column family handle missing while writing batch".to_owned(),
            )
        })?;
        let mut batch = WriteBatch::default();
        let head = if cf_name == cf::CF_ACTION_LOG {
            let links = rows
                .iter()
                .map(|(key, value)| (key.as_slice(), value.as_deref()));
            Some(chain::link_rows(
                &self.db,
                &mut batch,
                self.chain_head.clone(),
                links,
            )?)
        } else {
            None
        };
        for (key, value) in rows {
            match value {
                Some(value) => batch.put_cf(&cf, key, value),
                None => batch.delete_cf(&cf, key),
            }
        }
        write_durable(&self.db, batch).map_err(|error| write_failed(cf_name, error.to_string()))?;
        if head.is_some() {
            self.chain_head = head;
        }
        synapse_telemetry::metrics::counter!(STORAGE_WRITE_BATCH_FLUSHES_TOTAL, "trigger" => "write")
            .increment(1);
        Ok(())
    }
}

/// Applies a batch and returns once it is synced to the write-ahead log.
///
/// The synced WAL is what makes an acknowledged write survive a crash. Do not
/// add `flush_cf` for durability: it turns every small write into its own SST
/// plus a WAL rotation, and the next open has to replay all of those logs.
pub fn write_durable(db: &DB, batch: WriteBatch) -> Result<(), rocksdb::Error> {
    let mut options = WriteOptions::default();
    options.set_sync(true);
    db.write_opt(batch, &options)
}

fn sync_wal(db: &DB, trigger: &'static str) -> StorageResult<()> {
    db.flush_wal(true)
        .map_err(|error| write_failed("batcher", error.to_string()))?;
    synapse_telemetry::metrics::counter!(STORAGE_WRITE_BATCH_FLUSHES_TOTAL, "trigger" => trigger)
        .increment(1);
    Ok(())
}

fn write_failed(cf_name: &str, detail: String) -> StorageError {
    StorageError::WriteFailed {
        cf_name: cf_name.to_owned(),
        detail,
    }
}
