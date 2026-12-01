//! 在同一个 SQLite 事务上取帧；只有已取得的输入交给工作线程。
use super::DecodeJob;
use anyhow::{Context, Result, ensure};
use std::sync::{Mutex, mpsc};

/// 窗口包括已取走的任务和已解码、尚未消费的原文。消费者在调用线程运行，
/// 因而恢复仍顺序写文件，严格校验也不需要把未提交的索引暴露给第二个连接。
/// submit 返回尚未消费的任务数，供普通文件块共用解码额度。
pub(crate) fn run<T: Send>(
    workers: usize,
    produce: impl FnOnce(&mut dyn FnMut(T, DecodeJob) -> Result<usize>) -> Result<()>,
    mut consume: impl FnMut(T, Vec<u8>) -> Result<()>,
) -> Result<()> {
    let decode = |job: DecodeJob| {
        let (kind, bytes, _) = job.decode()?;
        ensure!(kind == crate::tree::DATA, "region is not data");
        Ok(bytes)
    };
    if workers <= 1 {
        return produce(&mut |tag, job| {
            consume(tag, decode(job)?)?;
            Ok(0)
        });
    }
    let (send, jobs) = mpsc::sync_channel::<(T, DecodeJob)>(workers);
    let jobs = Mutex::new(jobs);
    let (done, results) = mpsc::channel();
    std::thread::scope(|scope| {
        let mut started = 0;
        let mut pending = 0;
        let mut receive = || -> Result<()> {
            let (tag, bytes) = results.recv().context("region decoder stopped")?;
            consume(tag, bytes?)
        };
        let result = produce(&mut |tag, job| {
            if pending == workers {
                receive()?;
                pending -= 1;
            }
            if pending == started {
                let (jobs, done) = (&jobs, done.clone());
                std::thread::Builder::new().spawn_scoped(scope, move || {
                    loop {
                        let next = jobs.lock().unwrap().recv();
                        let Ok((tag, job)) = next else { break };
                        // 即使某一帧解码 panic，也要送回失败回执，否则满窗口的生产者可能永远等不到结果。
                        let result = std::panic::catch_unwind(|| decode(job))
                            .unwrap_or_else(|_| Err(anyhow::anyhow!("region decoder panicked")));
                        if done.send((tag, result)).is_err() {
                            break;
                        }
                    }
                })?;
                started += 1;
            }
            send.send((tag, job))
                .map_err(|_| anyhow::anyhow!("region decoder stopped"))?;
            pending += 1;
            Ok(pending)
        });
        drop(send);
        drop(done);
        result?;
        for _ in 0..pending {
            receive()?;
        }
        Ok(())
    })
}
